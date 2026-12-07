use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use dpi::{PhysicalPosition, PhysicalSize};
use euclid::Scale;
use servo::user_contents::UserStyleSheet;
use servo::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, Cursor,
    DeviceIndependentPixel, DeviceIntPoint, DeviceIntRect, DeviceIntSize, DevicePixel,
    EmbedderControl, InputEvent, JSValue, JavaScriptEvaluationError, LoadStatus, MediaMetadata,
    MediaPositionState, MediaSessionActionType, MediaSessionPlaybackState, Notification, Opts,
    PermissionRequest, PrefValue, Preferences, RgbaImage, ScreenshotCaptureError, ServoBuilder,
    SiteData, StorageType, Theme, UserContentManager, UserScript, WebViewBuilder,
};
use url::Url;

use crate::delegate::{ContentFilterFn, ServoDelegateImpl, SharedState, WebViewDelegateImpl};
use crate::dialog_handler::{DialogHandler, DialogMsg};
use crate::find_bar::FindResult;
use crate::primitive::WebViewFrame;
use crate::rendering::{ActiveRenderingContext, read_frame_into_sink};
use crate::waker::IcedEventLoopWaker;

// The Servo engine is a process-wide singleton on the main thread.
// `Servo(Rc<ServoInner>)` is !Send so thread_local is the right mechanism.
// All ServoState instances share the same engine via cheap Rc clones.
thread_local! {
    static ENGINE: RefCell<Option<(servo::Servo, IcedEventLoopWaker, async_channel::Receiver<()>)>> =
        const { RefCell::new(None) };
    /// Profile directory passed to Servo so it can persist cookies, HSTS, etc.
    /// Set once before the first `ServoState::new`; ignored after the engine starts.
    static PROFILE_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// Whether `getUserMedia` (camera & microphone) is enabled. Read when the
    /// engine starts and updatable at runtime via [`set_camera_microphone_enabled`].
    static WEBRTC_ENABLED: Cell<bool> = const { Cell::new(false) };
    /// Default web-content fonts. Read when the engine starts and updatable at
    /// runtime via [`set_web_fonts`].
    static WEB_FONTS: RefCell<Option<WebFonts>> = const { RefCell::new(None) };
    /// Port for the Servo remote devtools server, or `None` if disabled.
    /// Read once at engine startup — changing it afterwards has no effect.
    static DEVTOOLS_PORT: Cell<Option<u16>> = const { Cell::new(None) };
    /// Screen and window geometry reported to web content, or `None` until the
    /// host supplies it via [`set_screen_geometry`].
    static SCREEN_GEOMETRY: Cell<Option<ScreenGeometry>> = const { Cell::new(None) };
    /// Preferences the engine started with, kept for the WebDriver server,
    /// which resets them between sessions.
    #[cfg(feature = "webdriver")]
    static WEBDRIVER_PREFERENCES: RefCell<Option<Preferences>> = const { RefCell::new(None) };
    /// The process-wide gamepad reader. gilrs owns the device connections, so a
    /// second instance would compete with this one for the same events; every
    /// WebView shares it. `None` once opening the devices has failed.
    #[cfg(feature = "gamepad")]
    static GAMEPADS: RefCell<Option<Option<Rc<crate::gamepad::GamepadDelegateImpl>>>> =
        const { RefCell::new(None) };
}

/// The waker and preferences the WebDriver server needs, or `None` before the
/// engine has started.
#[cfg(feature = "webdriver")]
pub(crate) fn webdriver_engine_handles() -> Option<(IcedEventLoopWaker, Preferences)> {
    let waker =
        ENGINE.with(|engine| engine.borrow().as_ref().map(|(_, waker, _)| waker.clone()))?;
    let preferences = WEBDRIVER_PREFERENCES.with(|cell| cell.borrow().clone())?;
    Some((waker, preferences))
}

/// The shared gamepad reader, opened on first use.
#[cfg(feature = "gamepad")]
fn gamepads() -> Option<Rc<crate::gamepad::GamepadDelegateImpl>> {
    GAMEPADS.with(|cell| {
        cell.borrow_mut()
            .get_or_insert_with(|| crate::gamepad::GamepadDelegateImpl::new().map(Rc::new))
            .clone()
    })
}

/// Start the shared Servo engine before the first tab exists.
///
/// Building the engine spawns the constellation and the first script thread,
/// none of which need a rendering context. Calling this as early as possible —
/// before the window and its GPU context are created — lets that work overlap
/// with the rest of the application's start-up. [`ServoState::new`] calls it for
/// you; call it yourself only to start even earlier. Repeated calls are no-ops.
///
/// Settings that are only read at start-up — [`set_profile_dir`] and
/// [`set_devtools_enabled`] — must be applied before this call.
///
/// With the `gl-media` feature the call does nothing: the GL video handles come
/// from the first tab's rendering context and must be registered before the
/// engine starts, so the engine cannot start ahead of that context.
///
/// ```no_run
/// astrolabe_webview::start_engine();
/// ```
pub fn start_engine() {
    if cfg!(feature = "gl-media") {
        return;
    }
    engine(None);
}

/// Returns handles to the shared engine, starting it on the first call.
///
/// `rendering_ctx` supplies the GL handles for accelerated media, which have to
/// be registered before the engine starts. Pass `None` to start without them.
fn engine(
    rendering_ctx: Option<&ActiveRenderingContext>,
) -> (
    servo::Servo,
    IcedEventLoopWaker,
    async_channel::Receiver<()>,
) {
    ENGINE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some((servo, waker, rx)) = borrow.as_ref() {
            return (servo.clone(), waker.clone(), rx.clone());
        }

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (waker, rx) = IcedEventLoopWaker::new();
        let use_gl_media = register_gl_accelerated_media(rendering_ctx);
        let preferences = engine_preferences(use_gl_media);
        // The WebDriver server resets preferences between sessions, so it needs
        // the same set the browser started with.
        #[cfg(feature = "webdriver")]
        WEBDRIVER_PREFERENCES.with(|cell| *cell.borrow_mut() = Some(preferences.clone()));

        // Without a profile directory Servo keeps cookies, storage and caches
        // in temporary directories that it removes when it shuts down.
        let opts = Opts {
            storage_directory: PROFILE_DIR.with(|d| d.borrow().clone()),
            ..Default::default()
        };
        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(preferences)
            .event_loop_waker(Box::new(waker.clone()))
            .build();
        servo.setup_logging();
        servo.set_delegate(Rc::new(ServoDelegateImpl));
        // Create the shared user-content manager now so every WebView (including
        // engine-created popups) injects the same scripts/CSS.
        init_user_content(&servo);

        *borrow = Some((servo.clone(), waker.clone(), rx.clone()));
        (servo, waker, rx)
    })
}

/// Hands Servo the GL handles for hardware video decoding, returning whether it
/// should decode into shared GL textures rather than uploading CPU frames.
///
/// The handles come from the first tab's GPU context; the GStreamer pipelines
/// create their own contexts shared with it, so the per-frame readback/dmabuf
/// paths are unaffected. GL video decoding is opt-in (`gl-media` feature):
/// Servo currently composites GStreamer GL textures upside down. See the
/// feature comment in Cargo.toml.
fn register_gl_accelerated_media(rendering_ctx: Option<&ActiveRenderingContext>) -> bool {
    let handles = cfg!(feature = "gl-media")
        .then(|| rendering_ctx?.media_gl_handles())
        .flatten();
    let Some((display, api, context)) = handles else {
        return false;
    };
    servo::Servo::initialize_gl_accelerated_media(display, api, context);
    true
}

/// Builds the engine preferences from the process-wide settings.
fn engine_preferences(use_gl_media: bool) -> Preferences {
    let web_fonts = WEB_FONTS.with(|f| f.borrow().clone()).unwrap_or_default();
    let devtools_port = DEVTOOLS_PORT.with(Cell::get);
    let mut preferences = Preferences {
        // Decode video into GL textures shared with the rendering context
        // instead of CPU frame upload. Only effective when
        // initialize_gl_accelerated_media ran.
        media_glvideo_enabled: use_gl_media,
        // Permission-gated DOM APIs are off by default in Servo. Only enable
        // those that actually route through the embedder's permission prompt
        // (`EmbedderMsg::PromptPermission`): notifications, persistent storage,
        // and `navigator.permissions.request()`. Other features are
        // deliberately left off: Servo's getUserMedia grants camera/microphone
        // WITHOUT any prompt (a privacy hole), geolocation's prompt step is
        // unimplemented (it hangs), and Bluetooth is gated by a Cargo feature
        // that is not built in. Re-enable each here once Servo wires it to the
        // permission prompt.
        dom_notification_enabled: true,
        dom_permissions_enabled: true,
        dom_storage_manager_api_enabled: true,
        // Bluetooth routes through the embedder's device-selection dialog
        // (built with the `bluetooth` Cargo feature).
        dom_bluetooth_enabled: true,
        // getUserMedia is an explicit opt-in (auto-grants, no prompt).
        dom_webrtc_enabled: WEBRTC_ENABLED.with(Cell::get),
        // Remote devtools server (Firefox Remote Debugging Protocol).
        devtools_server_enabled: devtools_port.is_some(),
        devtools_server_listen_address: devtools_port
            .map(|p| format!("127.0.0.1:{p}"))
            .unwrap_or_default(),
        // Default web-content fonts (empty family = Servo default).
        fonts_serif: web_fonts.serif,
        fonts_sans_serif: web_fonts.sans_serif,
        fonts_monospace: web_fonts.monospace,
        fonts_default_size: web_fonts.default_size,
        fonts_default_monospace_size: web_fonts.monospace_size,
        ..Default::default()
    };
    crate::experimental::apply(&mut preferences);
    preferences
}

/// The screen and window geometry reported to web content, in physical pixels.
///
/// Backs `window.screen`, `window.screenLeft`/`screenTop` and
/// `window.outerWidth`/`outerHeight`. Set it with [`set_screen_geometry`];
/// until then web content sees the size of the rendering context instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenGeometry {
    /// Full size of the screen the window is on (`screen.width`/`height`).
    pub screen_size: PhysicalSize<u32>,
    /// Size of the screen available to windows — the full size minus panels and
    /// docks (`screen.availWidth`/`availHeight`). Window systems that do not
    /// report a work area should pass `screen_size`.
    pub available_size: PhysicalSize<u32>,
    /// Top-left corner of the window on the screen. Wayland does not expose
    /// window positions; pass the origin there.
    pub window_position: PhysicalPosition<i32>,
    /// Outer size of the window, including decorations.
    pub window_size: PhysicalSize<u32>,
}

/// Set the screen and window geometry reported to web content.
///
/// Applies to every WebView — the engine serves one window. Call again whenever
/// the window is resized, rescaled, or moved to another screen; content reads
/// the latest value on demand, so no reload is needed.
///
/// ```no_run
/// use astrolabe_webview::{ScreenGeometry, set_screen_geometry};
/// use dpi::{PhysicalPosition, PhysicalSize};
///
/// let screen = PhysicalSize::new(2560, 1440);
/// set_screen_geometry(ScreenGeometry {
///     screen_size: screen,
///     available_size: screen,
///     window_position: PhysicalPosition::new(0, 0),
///     window_size: PhysicalSize::new(1280, 800),
/// });
/// ```
pub fn set_screen_geometry(geometry: ScreenGeometry) {
    SCREEN_GEOMETRY.with(|cell| cell.set(Some(geometry)));
}

/// The geometry to answer Servo's `screen_geometry` delegate call with, in the
/// engine's own euclid types. `None` leaves Servo on its rendering-context
/// fallback.
pub(crate) fn servo_screen_geometry() -> Option<servo::ScreenGeometry> {
    let geometry = SCREEN_GEOMETRY.with(|cell| cell.get())?;
    let to_size = |size: PhysicalSize<u32>| {
        DeviceIntSize::new(
            i32::try_from(size.width).unwrap_or(i32::MAX),
            i32::try_from(size.height).unwrap_or(i32::MAX),
        )
    };
    Some(servo::ScreenGeometry {
        size: to_size(geometry.screen_size),
        available_size: to_size(geometry.available_size),
        window_rect: DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(geometry.window_position.x, geometry.window_position.y),
            to_size(geometry.window_size),
        ),
    })
}

/// Default fonts for web content — the page's serif, sans-serif, and monospace
/// families and base sizes, like a browser's font settings. An empty family
/// string uses Servo's built-in default for that generic family.
#[derive(Clone, Debug)]
pub struct WebFonts {
    pub serif: String,
    pub sans_serif: String,
    pub monospace: String,
    pub default_size: u64,
    pub monospace_size: u64,
}

impl Default for WebFonts {
    fn default() -> Self {
        // Mirrors Servo's own pref defaults.
        Self {
            serif: String::new(),
            sans_serif: String::new(),
            monospace: String::new(),
            default_size: 16,
            monospace_size: 13,
        }
    }
}

/// How web content's `prefers-color-scheme` should be chosen.
///
/// Pass this to [`ServoState::set_theme_preference`]. `FollowSystem` resolves to
/// the current COSMIC desktop light/dark setting; `Light` and `Dark` force a
/// fixed appearance regardless of the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    /// Follow the COSMIC desktop light/dark setting (the default).
    #[default]
    FollowSystem,
    /// Always report a light theme to web content.
    Light,
    /// Always report a dark theme to web content.
    Dark,
}

impl ThemePreference {
    /// Resolve to the concrete [`Theme`] to report to web content.
    ///
    /// `FollowSystem` reads the current COSMIC desktop theme via
    /// [`libcosmic::theme::active`]; `Light`/`Dark` map directly.
    pub fn resolve(self) -> Theme {
        match self {
            ThemePreference::Light => Theme::Light,
            ThemePreference::Dark => Theme::Dark,
            ThemePreference::FollowSystem => {
                if libcosmic::theme::active().cosmic().is_dark {
                    Theme::Dark
                } else {
                    Theme::Light
                }
            }
        }
    }
}

/// Configure the default fonts used to render web content.
///
/// Call before the first [`ServoState::new`] to apply from the first page load;
/// calling later updates the running engine and takes effect on the next load.
pub fn set_web_fonts(fonts: WebFonts) {
    apply_web_fonts(&fonts);
    WEB_FONTS.with(|f| *f.borrow_mut() = Some(fonts));
}

/// Push web-font preferences into the running engine, if any.
fn apply_web_fonts(fonts: &WebFonts) {
    with_engine(|servo| {
        servo.set_preference("fonts_serif", PrefValue::Str(fonts.serif.clone()));
        servo.set_preference("fonts_sans_serif", PrefValue::Str(fonts.sans_serif.clone()));
        servo.set_preference("fonts_monospace", PrefValue::Str(fonts.monospace.clone()));
        servo.set_preference("fonts_default_size", PrefValue::UInt(fonts.default_size));
        servo.set_preference(
            "fonts_default_monospace_size",
            PrefValue::UInt(fonts.monospace_size),
        );
    });
}

/// A single user script or stylesheet source with its optional on-disk path.
#[derive(Clone)]
pub struct UserContentItem {
    /// The script or CSS source text.
    pub source: String,
    /// The file it came from, if any. For scripts this becomes the reported
    /// `source_file`; for stylesheets it provides the base URL used to resolve
    /// relative `url()` references.
    pub path: Option<PathBuf>,
}

/// User scripts and stylesheets injected into every page, like a userscript
/// manager. Scripts run at document-start; stylesheets apply as user-origin CSS.
#[derive(Clone, Default)]
pub struct UserContent {
    pub scripts: Vec<UserContentItem>,
    pub stylesheets: Vec<UserContentItem>,
}

/// The shared user-content manager and the items currently applied to it, so a
/// later [`set_user_content`] can remove the old set before adding the new one.
#[derive(Default)]
struct UserContentState {
    desired: UserContent,
    manager: Option<Rc<UserContentManager>>,
    scripts: Vec<Rc<UserScript>>,
    styles: Vec<Rc<UserStyleSheet>>,
}

thread_local! {
    static USER_CONTENT: RefCell<UserContentState> =
        RefCell::new(UserContentState::default());
}

/// Sets the user scripts and stylesheets injected into every page, replacing any
/// previously set content.
///
/// Call before the first [`ServoState::new`] to apply from the first page load;
/// calling later updates the running engine and takes effect on the next load
/// (reload open tabs to apply immediately).
///
/// ```no_run
/// use astrolabe_webview::{UserContent, UserContentItem, set_user_content};
///
/// set_user_content(UserContent {
///     scripts: vec![UserContentItem {
///         source: "document.body.style.border = '2px solid red';".to_owned(),
///         path: None,
///     }],
///     stylesheets: vec![UserContentItem {
///         source: "a { text-decoration: underline; }".to_owned(),
///         path: None,
///     }],
/// });
/// ```
pub fn set_user_content(content: UserContent) {
    USER_CONTENT.with(|cell| {
        let mut state = cell.borrow_mut();
        state.desired = content;
        apply_user_content(&mut state);
    });
}

/// Creates the shared [`UserContentManager`] and applies the desired content.
/// Called once when the engine starts.
fn init_user_content(servo: &servo::Servo) {
    USER_CONTENT.with(|cell| {
        let mut state = cell.borrow_mut();
        state.manager = Some(Rc::new(UserContentManager::new(servo)));
        apply_user_content(&mut state);
    });
}

/// Returns the shared user-content manager, once the engine has started, for a
/// [`WebViewBuilder`]. New WebViews (including engine-created popups) share it.
pub(crate) fn user_content_manager() -> Option<Rc<UserContentManager>> {
    USER_CONTENT.with(|cell| cell.borrow().manager.clone())
}

/// Re-syncs the manager to `desired`: removes the previously added items and
/// adds the current set. No-op until the manager exists.
fn apply_user_content(state: &mut UserContentState) {
    let Some(manager) = state.manager.clone() else {
        return;
    };
    for script in state.scripts.drain(..) {
        manager.remove_script(script);
    }
    for sheet in state.styles.drain(..) {
        manager.remove_stylesheet(sheet);
    }
    for item in &state.desired.scripts {
        let script = Rc::new(UserScript::new(item.source.clone(), item.path.clone()));
        manager.add_script(script.clone());
        state.scripts.push(script);
    }
    for item in &state.desired.stylesheets {
        let url = item
            .path
            .as_ref()
            .and_then(|path| Url::from_file_path(path).ok())
            .unwrap_or_else(|| Url::parse("about:blank").expect("about:blank is a valid base URL"));
        let sheet = Rc::new(UserStyleSheet::new(item.source.clone(), url));
        manager.add_stylesheet(sheet.clone());
        state.styles.push(sheet);
    }
}

/// Enable the Servo remote devtools server on the given port.
///
/// Call once before the engine starts — that is, before [`start_engine`] or the
/// first [`ServoState::new`]. The engine is initialised only once per process,
/// so later calls have no effect.
///
/// The server implements the Firefox Remote Debugging Protocol. Once running,
/// connect from Firefox via *Remote Debugging → Connect to localhost:PORT*.
/// The default port used by servoshell is 7000; a common alternative is 9222.
pub fn set_devtools_enabled(port: u16) {
    DEVTOOLS_PORT.with(|c| c.set(Some(port)));
}

/// Configure the directory where Servo stores persistent data (cookies, HSTS, auth caches).
///
/// Call this once before the engine starts — that is, before [`start_engine`] or
/// the first [`ServoState::new`]. If the engine has already been initialised,
/// this call has no effect.
pub fn set_profile_dir(dir: PathBuf) {
    PROFILE_DIR.with(|d| *d.borrow_mut() = Some(dir));
}

/// Enable or disable `getUserMedia` (camera & microphone access). Off by default.
///
/// Servo grants media access without a per-request permission prompt, so this is
/// an all-or-nothing switch that should be exposed to the user as an explicit
/// opt-in. Call before the first [`ServoState::new`] to apply from the first page
/// load; calling afterwards updates the running engine and takes effect on the
/// next page load.
pub fn set_camera_microphone_enabled(enabled: bool) {
    WEBRTC_ENABLED.with(|c| c.set(enabled));
    with_engine(|servo| servo.set_preference("dom_webrtc_enabled", PrefValue::Bool(enabled)));
}

thread_local! {
    /// A pending remote-devtools connection request awaiting the app's decision.
    static PENDING_DEVTOOLS: RefCell<Option<DevtoolsRequest>> = const { RefCell::new(None) };
}

/// A request from the engine to allow or deny an incoming remote-devtools
/// connection.
///
/// The devtools server is bound to loopback (`127.0.0.1`), so every connection
/// is local. Respond with [`allow`](Self::allow) or [`deny`](Self::deny);
/// dropping without responding denies (Servo's default). The connecting client
/// is blocked until a response is sent.
pub struct DevtoolsRequest(AllowOrDenyRequest);

impl DevtoolsRequest {
    /// Allow the devtools client to connect.
    pub fn allow(self) {
        self.0.allow();
    }

    /// Deny the devtools client.
    pub fn deny(self) {
        self.0.deny();
    }
}

/// Stores a pending devtools-connection request and wakes the app to prompt.
/// Called by the engine delegate; a new request replaces any previous one,
/// which is dropped and thereby denied.
pub(crate) fn store_devtools_request(request: AllowOrDenyRequest) {
    PENDING_DEVTOOLS.with(|cell| *cell.borrow_mut() = Some(DevtoolsRequest(request)));
    wake_app();
}

/// Takes the pending devtools-connection request, if one is waiting. The app
/// should prompt the user and call [`DevtoolsRequest::allow`] or
/// [`DevtoolsRequest::deny`].
pub fn take_devtools_request() -> Option<DevtoolsRequest> {
    PENDING_DEVTOOLS.with(|cell| cell.borrow_mut().take())
}

/// Wakes the shared event loop, if the engine is running, so the app processes
/// newly stored engine-level state.
fn wake_app() {
    ENGINE.with(|cell| {
        if let Some((_, waker, _)) = cell.borrow().as_ref() {
            let _ = waker.sender().try_send(());
        }
    });
}

/// Flush Servo's session data to disk and tear down the shared engine.
///
/// Drop all [`ServoState`] instances **before** calling this so no other
/// `Servo` clone is alive. The final drop sends `CoreResourceMsg::Exit` and
/// waits for the resource thread to write `cookie_jar.json` and friends.
pub fn shutdown_engine() {
    ENGINE.with(|c| drop(c.borrow_mut().take()));
}

/// Run `f` with the shared engine if it has been initialised; otherwise do nothing.
pub(crate) fn with_engine<R>(f: impl FnOnce(&servo::Servo) -> R) -> Option<R> {
    ENGINE.with(|c| c.borrow().as_ref().map(|(servo, ..)| f(servo)))
}

/// Site data categories that can be listed and cleared: cookies, `localStorage`,
/// and `sessionStorage`. Servo's engine does not expose HTTP cache or IndexedDB
/// clearing, so those are intentionally absent.
pub(crate) fn all_storage_types() -> StorageType {
    StorageType::Cookies | StorageType::Local | StorageType::Session
}

/// List the sites that currently hold cookies or web storage, with the data
/// categories each one uses. Returns an empty list if the engine is not running.
pub fn list_site_data() -> Vec<SiteData> {
    with_engine(|servo| servo.site_data_manager().site_data(all_storage_types()))
        .unwrap_or_default()
}

/// Delete cookies and web storage for the given registrable domains.
///
/// The in-memory cookie jar is updated immediately; the (now reduced) jar is
/// written to disk on the next [`shutdown_engine`].
pub fn clear_site_data(sites: &[&str]) {
    with_engine(|servo| {
        servo
            .site_data_manager()
            .clear_site_data(sites, all_storage_types());
    });
}

/// Delete all cookies from the engine's cookie jar.
///
/// Web storage is left untouched — call [`clear_site_data`] for that. The empty
/// jar is persisted on the next [`shutdown_engine`].
pub fn clear_all_cookies() {
    with_engine(|servo| servo.site_data_manager().clear_cookies(None));
}

/// Drives a single browser tab: one WebView, one rendering context, one frame buffer.
///
/// All `ServoState` instances within a thread share a single [`servo::Servo`]
/// engine. Create the first state with [`ServoState::new`]; subsequent tabs use
/// the same engine automatically. Call [`ServoState::spin`] on **any** state
/// once per wake signal — it spins the shared engine and processes events for
/// all active WebViews.
///
/// # Example
///
/// ```no_run
/// use astrolabe_webview::ServoState;
/// use dpi::PhysicalSize;
/// use url::Url;
///
/// let url = Url::parse("https://example.com").unwrap();
/// let (state, rx) = ServoState::new(url, PhysicalSize::new(1024_u32, 768), 1.0);
/// ```
pub struct ServoState {
    // Servo engine lives in the thread_local ENGINE; stored here only for
    // method calls that need a &Servo (e.g. resize sends messages via the engine).
    servo: servo::Servo,
    webview: servo::WebView,
    rendering_ctx: ActiveRenderingContext,
    /// Shared pixel buffer filled directly by the engine delegate; pass
    /// [`ServoState::frame`] to [`crate::WebViewWidget::new`].
    frame: WebViewFrame,
    shared: Rc<SharedState>,
    dialog_handler: DialogHandler,
}

impl ServoState {
    /// Creates a tab loaded with `initial_url`.
    ///
    /// On the first call, this initialises the shared Servo engine. Subsequent
    /// calls reuse the same engine — no panic on repeated construction.
    ///
    /// `scale_factor` is the HiDPI scale of the display (e.g. `1.0`, `1.5`, `2.0`).
    ///
    /// Returns the state and a channel receiver. Pass the receiver to a single
    /// iced `Subscription` shared across all tabs. Calling [`ServoState::spin`]
    /// on any state processes events for all WebViews.
    pub fn new(
        initial_url: Url,
        size: PhysicalSize<u32>,
        scale_factor: f32,
    ) -> (Self, async_channel::Receiver<()>) {
        // Start the engine first so its constellation and script threads spin
        // up while the rendering context is still being created.
        start_engine();
        let rendering_ctx = ActiveRenderingContext::create(size);
        Self::new_with_context(initial_url, rendering_ctx, scale_factor)
    }

    /// Creates a tab with a pre-built rendering context.
    ///
    /// Use this in tests to inject a `SoftwareRenderingContext` directly.
    pub(crate) fn new_with_context(
        initial_url: Url,
        rendering_ctx: ActiveRenderingContext,
        scale_factor: f32,
    ) -> (Self, async_channel::Receiver<()>) {
        let (servo, waker, rx) = engine(Some(&rendering_ctx));

        let shared = SharedState::new();
        let frame = WebViewFrame::new();
        let delegate = Rc::new(WebViewDelegateImpl::new(
            rendering_ctx.as_rc(),
            shared.clone(),
            // The delegate fills the frame buffer in place — no intermediate copy.
            frame.sink(),
            // All tabs share the same waker sender — one wake covers all WebViews.
            waker.sender(),
        ));

        let mut builder = WebViewBuilder::new(&servo, rendering_ctx.as_rc())
            .url(initial_url)
            .hidpi_scale_factor(Scale::new(scale_factor))
            .delegate(delegate);
        if let Some(user_content) = user_content_manager() {
            builder = builder.user_content_manager(user_content);
        }
        #[cfg(feature = "gamepad")]
        if let Some(gamepads) = gamepads() {
            builder = builder.gamepad_delegate(gamepads);
        }
        let webview = builder.build();

        let state = Self {
            servo,
            webview,
            rendering_ctx,
            frame,
            shared,
            dialog_handler: DialogHandler::new(),
        };
        (state, rx)
    }

    /// Spins the shared Servo engine once, processing pending events for all WebViews.
    ///
    /// Call this on any `ServoState` — it does not matter which tab, since they
    /// all share the same underlying engine.
    pub fn spin(&self) {
        self.servo.spin_event_loop();
    }

    /// Loads `url` in this tab, replacing the current page.
    pub fn navigate(&self, url: Url) {
        self.webview.load(url);
    }

    /// Resizes the WebView and its rendering context to `size` (physical pixels).
    pub fn resize(&self, size: PhysicalSize<u32>) {
        self.webview.resize(size);
        self.rendering_ctx.as_rc().resize(size);
    }

    /// Update the HiDPI scale factor at runtime (e.g. when the window moves to
    /// a display with a different DPI). Servo re-derives the CSS viewport size
    /// from the current physical size and the new scale factor.
    pub fn set_scale_factor(&self, factor: f32) {
        self.webview.set_hidpi_scale_factor(
            Scale::<f32, DeviceIndependentPixel, DevicePixel>::new(factor),
        );
    }

    /// Sets the theme reported to web content, controlling the CSS
    /// `prefers-color-scheme` media feature (light vs. dark).
    ///
    /// Call this when the desktop switches between light and dark so pages that
    /// adapt their colors follow the system. New pages loaded afterwards inherit
    /// the last value set.
    ///
    /// ```no_run
    /// use astrolabe_webview::{ServoState, Theme};
    /// use url::Url;
    /// use dpi::PhysicalSize;
    ///
    /// let url = Url::parse("https://example.com").unwrap();
    /// let (state, _rx) = ServoState::new(url, PhysicalSize::new(800_u32, 600), 1.0);
    /// state.set_theme(Theme::Dark);
    /// ```
    pub fn set_theme(&self, theme: Theme) {
        self.webview.notify_theme_change(theme);
    }

    /// Sets the theme reported to web content from a [`ThemePreference`],
    /// resolving `FollowSystem` against the current COSMIC desktop theme.
    ///
    /// Prefer this over [`ServoState::set_theme`] when the embedder exposes a
    /// light/dark/follow-system choice. Call it again when the desktop theme
    /// changes (while `FollowSystem`) so pages keep following it.
    ///
    /// ```no_run
    /// use astrolabe_webview::{ServoState, ThemePreference};
    /// use url::Url;
    /// use dpi::PhysicalSize;
    ///
    /// let url = Url::parse("https://example.com").unwrap();
    /// let (state, _rx) = ServoState::new(url, PhysicalSize::new(800_u32, 600), 1.0);
    /// state.set_theme_preference(ThemePreference::FollowSystem);
    /// ```
    pub fn set_theme_preference(&self, preference: ThemePreference) {
        self.set_theme(preference.resolve());
    }

    /// Navigates back one entry in this tab's session history.
    pub fn go_back(&self) {
        self.webview.go_back(1);
    }

    /// Navigates forward one entry in this tab's session history.
    pub fn go_forward(&self) {
        self.webview.go_forward(1);
    }

    /// Reloads the current page.
    pub fn reload(&self) {
        self.webview.reload();
    }

    /// Sets the page zoom factor (e.g. `1.0` = 100 %, `1.5` = 150 %).
    ///
    /// This adjusts the page's `devicePixelRatio` and reflows layout, unlike
    /// pinch zoom which only magnifies the viewport. Servo clamps the value to
    /// the inclusive range `[0.1, 10.0]`.
    pub fn set_page_zoom(&self, zoom: f32) {
        self.webview.set_page_zoom(zoom);
    }

    /// Returns the current page zoom factor (`1.0` = 100 %).
    pub fn page_zoom(&self) -> f32 {
        self.webview.page_zoom()
    }

    /// Forwards a mouse or keyboard [`InputEvent`] to the page.
    pub fn send_input(&self, event: InputEvent) {
        self.webview.notify_input_event(event);
    }

    /// Forwards a keyboard event to the engine **only if it is a bare modifier
    /// key** (Control/Shift/Alt/Super); any other key is ignored.
    ///
    /// The engine tracks a single global keyboard-modifier state (used e.g. for
    /// its built-in Ctrl+click "open in new tab"). Feed this from a window-level
    /// key listener so a modifier release is not missed when a non-webview page
    /// is shown — otherwise the modifier sticks and ordinary clicks are treated
    /// as Ctrl+click. Because only modifier keys pass through, this never
    /// forwards typed content and cannot leak keystrokes; route real input
    /// through [`crate::WebViewWidget`], which gates it to the focused page.
    pub fn send_modifier_key(&self, event: &libcosmic::iced::keyboard::Event) {
        if crate::input::is_bare_modifier_key(event)
            && let Some(input_event) = crate::input::keyboard_event_to_servo(event)
        {
            self.webview.notify_input_event(input_event);
        }
    }

    /// Returns the shared frame buffer for this tab.
    ///
    /// Pass it to [`crate::WebViewWidget::new`] in `view()`. The engine fills
    /// it directly when new frames arrive — the application never needs to
    /// copy pixel data.
    pub fn frame(&self) -> &WebViewFrame {
        &self.frame
    }

    /// Controls whether this tab performs per-frame readback.
    ///
    /// Set `false` for background tabs: compositing and pixel readback are
    /// skipped entirely while hidden. On becoming visible again, the most
    /// recent frame is painted and read back immediately, so there is no
    /// stale-content flash when switching tabs.
    pub fn set_visible(&self, visible: bool) {
        self.shared.visible.set(visible);
        if visible && self.shared.frame_pending.replace(false) {
            self.webview.paint();
            if read_frame_into_sink(&self.rendering_ctx.as_rc(), &self.frame.sink()) {
                self.shared
                    .frame_generation
                    .set(self.shared.frame_generation.get().wrapping_add(1));
            }
        }
    }

    /// Captures the most recently rendered frame as a top-down image.
    ///
    /// This is an on-demand GPU readback intended for occasional use — it is
    /// **not** part of the per-frame render path and allocates a fresh image
    /// each call. It reads whatever was drawn last, which may be a half-drawn
    /// page; [`take_screenshot`](Self::take_screenshot) waits for a finished one.
    pub fn screenshot(&self) -> Option<RgbaImage> {
        let rect = DeviceIntRect::from_size(self.webview.size().to_i32());
        self.rendering_ctx.as_rc().read_to_image(rect)
    }

    /// Captures the page once it has finished rendering, as a top-down image.
    ///
    /// Unlike [`screenshot`](Self::screenshot), this waits until the page is
    /// complete: every frame has fired its `load` event, images and web fonts
    /// are loaded, and no frames are pending. Use it where a half-drawn page
    /// would be wrong, such as tab thumbnails.
    ///
    /// The image is taken when the engine next paints this tab, so for a hidden
    /// tab it never arrives; bound the wait with a timeout. The future resolves
    /// to [`ScreenshotCaptureError::WebViewDoesNotExist`] if the engine drops
    /// the request.
    ///
    /// ```no_run
    /// # use astrolabe_webview::ServoState;
    /// # async fn f(state: &ServoState) {
    /// let pending = state.take_screenshot();
    /// if let Ok(image) = pending.await {
    ///     println!("{}x{}", image.width(), image.height());
    /// }
    /// # }
    /// ```
    pub fn take_screenshot(
        &self,
    ) -> impl Future<Output = Result<RgbaImage, ScreenshotCaptureError>> + Send + 'static {
        let (tx, rx) = async_channel::bounded(1);
        self.webview.take_screenshot(None, move |result| {
            // The receiver is gone if the caller stopped waiting; nothing to do.
            let _ = tx.try_send(result);
        });
        async move {
            rx.recv()
                .await
                .unwrap_or(Err(ScreenshotCaptureError::WebViewDoesNotExist))
        }
    }

    /// How many loads this tab has started.
    ///
    /// Read it before asking for a navigation and compare afterwards: the tab
    /// reports [`LoadStatus::Complete`] for the page it is *already* showing,
    /// so the status alone cannot say whether the new load has finished.
    pub fn load_generation(&self) -> u64 {
        self.shared.load_generation.get()
    }

    /// Returns the load status of the page currently loading or loaded in this tab.
    pub fn load_status(&self) -> LoadStatus {
        self.shared.load_status.get()
    }

    /// Whether the page has active animations (CSS transitions/animations or
    /// `requestAnimationFrame` callbacks) and therefore needs the event loop
    /// spun at the display refresh rate to advance them.
    ///
    /// Drive a `libcosmic::iced::window::frames` subscription with this so a
    /// foreground animating tab is clocked at vsync rather than as fast as the
    /// CPU allows.
    pub fn animating(&self) -> bool {
        self.webview.animating()
    }

    /// Install or remove a content filter for this tab.
    ///
    /// The closure receives `(request_url, resource_type, source_url)` and
    /// returns `true` when the request should be blocked. `resource_type` is
    /// the adblock resource-type string ("script", "image", "stylesheet", …).
    /// Pass `None` to disable filtering.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use astrolabe_webview::ServoState;
    /// # use std::sync::Arc;
    /// # fn f(state: &ServoState) {
    /// // Block all image requests.
    /// state.set_content_filter(Some(Arc::new(|_url, resource_type, _source| {
    ///     resource_type == "image"
    /// })));
    /// # }
    /// ```
    pub fn set_content_filter(&self, filter: Option<ContentFilterFn>) {
        *self.shared.content_filter.lock().unwrap() = filter;
    }

    /// Returns a monotonically increasing counter that increments each time
    /// a new rendered frame is available.
    pub fn frame_generation(&self) -> u64 {
        self.shared.frame_generation.get()
    }

    /// Returns a clone of the shared wake receiver for use in an iced `Subscription`.
    ///
    /// All `ServoState` instances return the same underlying channel. Create one
    /// iced subscription for the whole application, not one per tab.
    pub fn waker_rx(&self) -> async_channel::Receiver<()> {
        ENGINE.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|(_, _, rx)| rx.clone())
                .expect("ENGINE is initialised before waker_rx is called")
        })
    }

    /// Takes the pending dialog or file-picker control, if any.
    pub fn take_dialog(&self) -> Option<EmbedderControl> {
        self.shared.pending_dialog.borrow_mut().take()
    }

    /// Route the pending dialog control to the built-in dialog handler.
    pub fn handle_dialog_control(
        &mut self,
        control: EmbedderControl,
    ) -> Option<libcosmic::iced::Task<DialogMsg>> {
        self.dialog_handler.accept(control)
    }

    /// Forward a [`DialogMsg`] produced by the built-in dialog widgets to the handler.
    pub fn update_dialog(&mut self, msg: DialogMsg) {
        self.dialog_handler.update(msg);
    }

    /// Build the current pending dialog element for `Application::dialog()`.
    pub fn dialog_view(&self) -> Option<libcosmic::Element<'_, DialogMsg>> {
        self.dialog_handler.view()
    }

    /// Takes the pending HTTP authentication request, if any.
    pub fn take_auth_request(&self) -> Option<AuthenticationRequest> {
        self.shared.pending_auth.borrow_mut().take()
    }

    /// Takes the pending permission request, if any.
    ///
    /// The embedder responds by calling [`PermissionRequest::allow`] or
    /// [`PermissionRequest::deny`]; dropping the request without responding
    /// sends the default (deny) reply.
    pub fn take_permission_request(&self) -> Option<PermissionRequest> {
        self.shared.pending_permission.borrow_mut().take()
    }

    /// This WebView's engine-side identifier, which WebDriver commands address.
    #[cfg(feature = "webdriver")]
    pub fn webview_id(&self) -> servo::WebViewId {
        self.webview.id()
    }

    /// Hands a WebDriver command to the engine.
    ///
    /// For the commands the embedder does not own itself — scripts, cookies,
    /// element queries — the engine knows how to answer and holds the reply
    /// channel the command carries.
    #[cfg(feature = "webdriver")]
    pub fn execute_webdriver_command(&self, command: servo::WebDriverCommandMsg) {
        self.servo.execute_webdriver_command(command);
    }

    /// Feeds pending gamepad input into this WebView, returning `true` while a
    /// gamepad is connected.
    ///
    /// Servo does not read input devices; the embedder polls them. Call this on
    /// a regular tick for the tab the user is looking at — a page only sees the
    /// pads while it is polled. The return value says whether polling needs to
    /// stay frequent: with nothing connected there is nothing to miss.
    ///
    /// Only present with the `gamepad` feature, which also turns on Servo's.
    #[cfg(feature = "gamepad")]
    pub fn poll_gamepads(&self) -> bool {
        gamepads().is_some_and(|gamepads| gamepads.poll(&self.webview))
    }

    /// Takes the pending `beforeunload` request, if any.
    ///
    /// A page with unsaved work asks before it is discarded. The embedder
    /// answers with [`AllowOrDenyRequest::allow`] to let the navigation or close
    /// proceed, or [`AllowOrDenyRequest::deny`] to keep the page; dropping the
    /// request allows the unload, which is Servo's own default.
    pub fn take_unload_request(&self) -> Option<AllowOrDenyRequest> {
        self.shared.pending_unload.borrow_mut().take()
    }

    /// Takes every desktop notification the page has posted since the last call,
    /// oldest first.
    ///
    /// Servo has already applied the site's notification permission, so anything
    /// returned here is cleared to display.
    pub fn take_notifications(&self) -> Vec<Notification> {
        std::mem::take(&mut *self.shared.pending_notifications.borrow_mut())
    }

    /// Takes the pending Bluetooth device-selection request, if any.
    ///
    /// The embedder responds by calling
    /// [`BluetoothDeviceSelectionRequest::pick_device`] or
    /// [`BluetoothDeviceSelectionRequest::cancel`]; dropping it without
    /// responding cancels the request.
    pub fn take_bluetooth_request(&self) -> Option<BluetoothDeviceSelectionRequest> {
        self.shared.pending_bluetooth.borrow_mut().take()
    }

    /// Takes the next WebView the engine opened for the embedder — via
    /// `window.open()`, a `target="_blank"` link, or a Ctrl/middle-click that
    /// Servo routes through the engine — as a ready-to-use tab.
    ///
    /// Returns one [`ServoState`] per call in FIFO order; call it in a loop until
    /// it yields `None`. Each returned state shares the process-wide engine and
    /// owns its own rendering context and frame buffer, exactly like one from
    /// [`ServoState::new`]. Drop the returned state to reject the popup.
    ///
    /// The new page's URL is not known synchronously; read it from
    /// [`ServoState::current_url`] once the engine reports it.
    pub fn take_pending_new_tab(&self) -> Option<ServoState> {
        let pending = {
            let mut queue = self.shared.pending_new_tabs.borrow_mut();
            if queue.is_empty() {
                return None;
            }
            queue.remove(0)
        };
        Some(ServoState {
            servo: self.servo.clone(),
            webview: pending.webview,
            rendering_ctx: pending.rendering_ctx,
            frame: pending.frame,
            shared: pending.shared,
            dialog_handler: DialogHandler::new(),
        })
    }

    /// Takes the favicon the engine last reported for the page, if a new one has
    /// arrived since the previous call.
    ///
    /// The engine resolves `<link rel="icon">` (including SVG and `data:` URIs)
    /// and the default location, so this is more accurate than fetching
    /// `/favicon.ico`. Returns an [`RgbaImage`]; `None` when nothing new is
    /// pending. Prefer this over a network fetch and fall back to fetching only
    /// when the engine never reports one.
    pub fn take_favicon(&self) -> Option<RgbaImage> {
        self.shared.pending_favicon.borrow_mut().take()
    }

    /// Returns `true` once if page content closed this WebView via
    /// `window.close()`.
    ///
    /// Consumes the signal: subsequent calls return `false` until another close
    /// occurs. The app should remove the corresponding tab, though it may refuse
    /// to close the last remaining one.
    pub fn take_closed(&self) -> bool {
        self.shared.closed.replace(false)
    }

    /// Returns a counter that increases on every Media Session event.
    ///
    /// The Media Session state types do not implement `PartialEq`, so compare
    /// this value against a stored one to detect when metadata, playback state,
    /// or position have changed and system media controls need refreshing.
    pub fn media_generation(&self) -> u64 {
        self.shared.media_generation.get()
    }

    /// Returns the page's latest Media Session metadata (title/artist/album).
    pub fn media_metadata(&self) -> Option<MediaMetadata> {
        self.shared.media_metadata.borrow().clone()
    }

    /// Returns the page's latest Media Session playback state.
    pub fn media_playback_state(&self) -> Option<MediaSessionPlaybackState> {
        self.shared.media_playback.borrow().clone()
    }

    /// Returns the page's latest Media Session position state.
    pub fn media_position(&self) -> Option<MediaPositionState> {
        self.shared.media_position.borrow().clone()
    }

    /// Sends a Media Session action (play/pause/seek/next/prev/…) to the page,
    /// e.g. in response to a hardware media key or a system media control.
    pub fn send_media_action(&self, action: MediaSessionActionType) {
        self.webview.notify_media_session_action_event(action);
    }

    /// Returns the current cursor shape as last reported by the page.
    pub fn cursor(&self) -> Cursor {
        self.shared.cursor.get()
    }

    /// Returns the URL of the hyperlink currently under the cursor, if any.
    ///
    /// The page reports this on hover; embedders use it to open a link in a new
    /// tab on middle-click or Ctrl+click.
    pub fn hovered_link(&self) -> Option<String> {
        self.shared.status_text.borrow().clone()
    }

    /// Returns `true` when the page has requested fullscreen mode.
    pub fn is_fullscreen(&self) -> bool {
        self.shared.is_fullscreen.get()
    }

    /// Returns the most recent URL reported by the page, if any.
    pub fn current_url(&self) -> Option<Url> {
        self.shared.current_url.borrow().clone()
    }

    /// Returns the most recent page title reported by the page, if any.
    pub fn title(&self) -> Option<String> {
        self.shared.title.borrow().clone()
    }

    /// Returns `true` when there is a previous entry to go back to.
    pub fn can_go_back(&self) -> bool {
        self.shared.can_go_back.get()
    }

    /// Returns `true` when there is a next entry to go forward to.
    pub fn can_go_forward(&self) -> bool {
        self.shared.can_go_forward.get()
    }

    /// Takes the crash info if a pipeline has panicked since the last call.
    pub fn take_crash(&self) -> Option<(String, Option<String>)> {
        self.shared.crashed.borrow_mut().take()
    }

    // ── Find-in-page ─────────────────────────────────────────────────────────

    /// Start a new find session: inject `<mark>` elements for all matches,
    /// highlight the current match in orange, and scroll it into view.
    ///
    /// Returns a [`FindResult`] with `total` and `current = 1` (or both zero).
    ///
    /// `wrap` is ignored here (a fresh search always lands on the first match);
    /// it applies only to [`find_next`](Self::find_next) and
    /// [`find_prev`](Self::find_prev).
    ///
    /// Uses DOM mutation (`<mark>` elements + injected CSS) rather than
    /// `window.find()` (absent in Servo) or `Selection` (not rendered visually
    /// in Servo's embedder mode).
    pub fn find(
        &self,
        query: &str,
        case_sensitive: bool,
        _wrap: bool,
    ) -> libcosmic::iced::Task<FindResult> {
        if query.is_empty() {
            self.find_clear();
            return libcosmic::iced::Task::done(FindResult::default());
        }
        let q = escape_js(query);
        let flags = if case_sensitive { "g" } else { "gi" };
        let script = format!(
            r#"(function(){{
                var old=document.querySelectorAll('mark.cf');
                for(var i=0;i<old.length;i++){{
                    var par=old[i].parentNode;
                    if(par)par.replaceChild(document.createTextNode(old[i].textContent),old[i]);
                }}
                if(document.body)document.body.normalize();
                window.__astrolabeFind=null;
                if(!document.body)return 0;
                if(!document.getElementById('cf-style')){{
                    var s=document.createElement('style');
                    s.id='cf-style';
                    s.textContent='mark.cf{{background:#ffff00!important;color:#000000!important;border-radius:2px}}mark.cfc{{background:#ff8000!important;color:#000000!important}}';
                    document.head.appendChild(s);
                }}
                var regex=new RegExp("{q}".replace(/[.*+?^${{}}()|[\]\\]/g,'\\$&'),'{flags}');
                var walker=document.createTreeWalker(document.body,4);
                var textNodes=[];
                var node;
                while((node=walker.nextNode())){{
                    var pn=node.parentNode;
                    var pname=pn?pn.nodeName:'';
                    if(pname!=='SCRIPT'&&pname!=='STYLE'&&pname!=='NOSCRIPT'&&pname!=='MARK'){{
                        textNodes.push(node);
                    }}
                }}
                var marks=[];
                for(var ti=0;ti<textNodes.length;ti++){{
                    var tn=textNodes[ti];
                    if(!tn.parentNode)continue;
                    var text=tn.nodeValue;
                    var parts=[];
                    regex.lastIndex=0;
                    var m;
                    var lastIdx=0;
                    var hasMatch=false;
                    while((m=regex.exec(text))!==null){{
                        hasMatch=true;
                        if(m.index>lastIdx)parts.push(document.createTextNode(text.slice(lastIdx,m.index)));
                        var mark=document.createElement('mark');
                        mark.className='cf';
                        mark.textContent=m[0];
                        parts.push(mark);
                        marks.push(mark);
                        lastIdx=m.index+m[0].length;
                    }}
                    if(hasMatch){{
                        if(lastIdx<text.length)parts.push(document.createTextNode(text.slice(lastIdx)));
                        var parent=tn.parentNode;
                        if(parent){{
                            for(var pi=0;pi<parts.length;pi++)parent.insertBefore(parts[pi],tn);
                            parent.removeChild(tn);
                        }}
                    }}
                }}
                window.__astrolabeFind={{marks:marks,current:0}};
                if(marks.length>0){{
                    marks[0].className='cf cfc';
                    marks[0].scrollIntoView({{block:'nearest'}});
                }}
                return marks.length;
            }})()"#,
        );
        self.eval_js(script, |val| {
            let total = match val {
                JSValue::Number(n) => n as usize,
                _ => 0,
            };
            FindResult {
                current: if total > 0 { 1 } else { 0 },
                total,
            }
        })
    }

    /// Navigate to the next match in the page.
    ///
    /// Updates the `cfc` CSS class on `<mark>` elements to advance the
    /// highlighted match and scrolls it into view. Returns the new 1-based
    /// current index, or `0` if there are no matches or wrap is disabled and
    /// the last match is already selected.
    pub fn find_next(&self, wrap: bool) -> libcosmic::iced::Task<usize> {
        let script = format!(
            r#"(function(){{
                if(!window.__astrolabeFind)return 0;
                var f=window.__astrolabeFind;
                var total=f.marks.length;
                if(total===0)return 0;
                var next=f.current+1;
                if(next>=total){{
                    if(!{wrap})return f.current+1;
                    next=0;
                }}
                f.marks[f.current].className='cf';
                f.current=next;
                f.marks[next].className='cf cfc';
                f.marks[next].scrollIntoView({{block:'nearest'}});
                return next+1;
            }})()"#,
        );
        self.eval_js(script, |val| match val {
            JSValue::Number(n) => n as usize,
            _ => 0,
        })
    }

    /// Navigate to the previous match in the page.
    ///
    /// Like [`find_next`](Self::find_next) but searches backwards. Returns the new 1-based
    /// current index, or `0` if there are no matches.
    pub fn find_prev(&self, wrap: bool) -> libcosmic::iced::Task<usize> {
        let script = format!(
            r#"(function(){{
                if(!window.__astrolabeFind)return 0;
                var f=window.__astrolabeFind;
                var total=f.marks.length;
                if(total===0)return 0;
                var prev=f.current-1;
                if(prev<0){{
                    if(!{wrap})return f.current+1;
                    prev=total-1;
                }}
                f.marks[f.current].className='cf';
                f.current=prev;
                f.marks[prev].className='cf cfc';
                f.marks[prev].scrollIntoView({{block:'nearest'}});
                return prev+1;
            }})()"#,
        );
        self.eval_js(script, |val| match val {
            JSValue::Number(n) => n as usize,
            _ => 0,
        })
    }

    /// Clear the current find session: remove all injected `<mark>` elements
    /// and restore the original text nodes.
    pub fn find_clear(&self) {
        self.webview.evaluate_javascript(
            r#"(function(){
                if(window.__astrolabeFind){
                    var marks=window.__astrolabeFind.marks;
                    for(var i=0;i<marks.length;i++){
                        var m=marks[i];
                        var parent=m.parentNode;
                        if(parent)parent.replaceChild(document.createTextNode(m.textContent),m);
                    }
                    window.__astrolabeFind=null;
                }
                if(document.body)document.body.normalize();
            })()"#,
            |_| {},
        );
    }

    /// Evaluate a JS snippet and map its result to `T`.
    ///
    /// The task resolves when Servo calls the evaluation callback. Script errors
    /// or evaluation failures resolve to `T::default()`.
    fn eval_js<T: Default + Send + 'static>(
        &self,
        script: String,
        parse: impl FnOnce(JSValue) -> T + Send + 'static,
    ) -> libcosmic::iced::Task<T> {
        let (tx, rx) = async_channel::bounded::<T>(1);
        self.webview.evaluate_javascript(
            script,
            move |result: Result<JSValue, JavaScriptEvaluationError>| {
                let val = result.unwrap_or(JSValue::Null);
                let _ = tx.try_send(parse(val));
            },
        );
        libcosmic::iced::Task::future(async move { rx.recv().await.unwrap_or_default() })
    }
}

/// Escape a Rust string for safe embedding in a JavaScript double-quoted string literal.
fn escape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::rendering::ActiveRenderingContext;

    #[test]
    fn theme_preference_resolves_explicit_choices() {
        assert_eq!(ThemePreference::Light.resolve(), Theme::Light);
        assert_eq!(ThemePreference::Dark.resolve(), Theme::Dark);
    }

    #[test]
    fn theme_preference_follow_system_resolves_without_panicking() {
        // Depends on the ambient desktop theme; assert only that it resolves to a
        // valid variant rather than hard-coding light or dark.
        let theme = ThemePreference::FollowSystem.resolve();
        assert!(matches!(theme, Theme::Light | Theme::Dark));
    }

    #[test]
    fn theme_preference_defaults_to_follow_system() {
        assert_eq!(ThemePreference::default(), ThemePreference::FollowSystem);
    }

    #[test]
    fn screen_geometry_converts_to_engine_types() {
        set_screen_geometry(ScreenGeometry {
            screen_size: PhysicalSize::new(2560, 1440),
            available_size: PhysicalSize::new(2560, 1392),
            window_position: PhysicalPosition::new(10, 20),
            window_size: PhysicalSize::new(1280, 800),
        });

        let geometry = servo_screen_geometry().expect("geometry was just set");
        assert_eq!(geometry.size, DeviceIntSize::new(2560, 1440));
        assert_eq!(geometry.available_size, DeviceIntSize::new(2560, 1392));
        assert_eq!(geometry.window_rect.min, DeviceIntPoint::new(10, 20));
        assert_eq!(geometry.window_rect.size(), DeviceIntSize::new(1280, 800));
    }

    /// Sizes beyond `i32::MAX` are nonsensical but must not panic; they saturate.
    #[test]
    fn screen_geometry_saturates_oversized_values() {
        set_screen_geometry(ScreenGeometry {
            screen_size: PhysicalSize::new(u32::MAX, 1440),
            ..ScreenGeometry::default()
        });

        let geometry = servo_screen_geometry().expect("geometry was just set");
        assert_eq!(geometry.size, DeviceIntSize::new(i32::MAX, 1440));
    }

    #[test]
    fn loads_about_blank() {
        let size = PhysicalSize::new(400_u32, 300);
        let url = Url::parse("about:blank").expect("valid url");
        // Use software rendering — matches Servo's own integration test suite.
        let ctx = ActiveRenderingContext::software(size);
        let (state, _rx) = ServoState::new_with_context(url, ctx, 1.0);

        let deadline = Instant::now() + Duration::from_secs(30);
        while state.load_status() != LoadStatus::Complete {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for about:blank; status={:?}",
                state.load_status()
            );
            state.spin();
            std::thread::sleep(Duration::from_millis(1));
        }

        assert_eq!(state.load_status(), LoadStatus::Complete);
    }
}
