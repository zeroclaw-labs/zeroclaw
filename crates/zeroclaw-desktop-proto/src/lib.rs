//! Wire protocol `zeroclaw.desktop.v1` between ZeroClaw and a private,
//! session-bound desktop sidecar (RFC #6909, tracker #11015).
//!
//! # Security boundary
//!
//! - **ZeroClaw owns** capability admission, application allowlists, trusted
//!   confirmation (RFC #7155 [`ActionFingerprint`] / [`TrustedConfirmation`]),
//!   non-interactive session arming, observation privacy/retention, and sidecar
//!   process lifecycle.
//! - **The sidecar owns** OS display, accessibility (AX / AT-SPI / UIA),
//!   screenshot capture, and input-synthesis APIs. It never accepts ambient
//!   unauthenticated connections and never exposes an unrestricted desktop
//!   control API outside a verified session handshake.
//!
//! # Wire framing
//!
//! Each frame is a single UTF-8 JSON object terminated by `\n` (NDJSON) over
//! the private stdin/stdout pipes of the runtime-owned sidecar child process.
//! Sidecar diagnostics go to stderr only. Frames larger than
//! [`MAX_FRAME_BYTES`] are rejected fail-closed by both peers.
//!
//! # Session authentication & generation fencing
//!
//! 1. Immediately after spawn, the client sends [`Request::Hello`] carrying
//!    [`PROTOCOL_VERSION`] and a 256-bit random `session_token` (over stdin,
//!    never argv or environment variables).
//! 2. The sidecar validates the version, stores `session_token`, generates a
//!    fresh `generation_id` unique to this process incarnation, and replies with
//!    [`ResponsePayload::Hello`].
//! 3. Every subsequent [`RequestEnvelope`] must carry the exact `session_token`
//!    and `generation_id`. Every mutating request additionally carries a
//!    [`RevalidationPrecondition`] that the sidecar verifies immediately before
//!    emitting any OS accessibility or input event; any drift fails closed with
//!    [`ProtocolErrorCode::TargetDrift`] and zero OS events.

use serde::{Deserialize, Serialize};

/// Current protocol version identifier negotiated in [`Request::Hello`].
pub const PROTOCOL_VERSION: &str = "zeroclaw.desktop.v1";

/// Hard upper bound on a single NDJSON wire frame (24 MiB, accommodating a
/// bounded base64-encoded PNG screenshot plus metadata without unbounded
/// memory allocation).
pub const MAX_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// Maximum number of accessibility nodes a single `InspectAxTree` response may
/// carry (bounds untrusted application UI trees per RFC #6909).
pub const MAX_AX_NODES_LIMIT: u32 = 2_000;

/// Maximum traversal depth for `InspectAxTree`.
pub const MAX_AX_DEPTH_LIMIT: u8 = 32;

/// Maximum number of characters accepted by a single keyboard `TypeText` call.
pub const MAX_TYPE_TEXT_CHARS: usize = 4_096;

/// Maximum number of drag interpolation steps accepted in one bounded action.
pub const MAX_DRAG_STEPS: u32 = 100;

/// Encode a wire message as a single NDJSON line, enforcing
/// [`MAX_FRAME_BYTES`].
pub fn encode_frame<T: Serialize>(value: &T) -> Result<String, FrameError> {
    let mut line = serde_json::to_string(value).map_err(FrameError::Serialize)?;
    line.push('\n');
    if line.len() > MAX_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge {
            actual: line.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    Ok(line)
}

/// Decode one NDJSON line into a typed wire message, enforcing
/// [`MAX_FRAME_BYTES`] before JSON parsing.
pub fn decode_frame<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, FrameError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge {
            actual: line.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(FrameError::EmptyFrame);
    }
    serde_json::from_str(trimmed).map_err(FrameError::Deserialize)
}

/// Wire framing error returned by [`encode_frame`] and [`decode_frame`].
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("protocol frame exceeds maximum size ({actual} bytes > {max} bytes)")]
    FrameTooLarge { actual: usize, max: usize },
    #[error("protocol frame is empty")]
    EmptyFrame,
    #[error("failed to serialize protocol frame: {0}")]
    Serialize(serde_json::Error),
    #[error("failed to deserialize protocol frame: {0}")]
    Deserialize(serde_json::Error),
}

// ── Geometry & Display Types ─────────────────────────────────────────

/// Global logical-point coordinate on the virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LogicalPoint {
    pub x: f64,
    pub y: f64,
}

/// Axis-aligned rectangle in global OS logical-point coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    /// Whether this rectangle has strictly positive, finite dimensions and
    /// finite origin coordinates.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    /// Whether `point` lies inside `[x, x + width] x [y, y + height]`.
    #[must_use]
    pub fn contains_point(self, point: LogicalPoint) -> bool {
        self.is_valid()
            && point.x.is_finite()
            && point.y.is_finite()
            && point.x >= self.x
            && point.x <= self.x + self.width
            && point.y >= self.y
            && point.y <= self.y + self.height
    }
}

/// Active display metadata in OS logical-point coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Zero-based index; index `0` is always the OS primary display.
    /// Sidecars must never promote a secondary display to index `0` when the
    /// primary display is unavailable.
    pub index: u32,
    /// Platform-native display identifier (e.g. macOS `CGDirectDisplayID`).
    pub native_id: u32,
    /// Display bounds in global logical points.
    pub bounds: LogicalRect,
    /// Backing scale factor (e.g. `2.0` on macOS Retina displays).
    pub scale_factor: f64,
    /// True only for the OS-reported primary display.
    pub is_primary: bool,
}

// ── Application, Window & Accessibility Identity ─────────────────────

/// Platform-verified application identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppIdentity {
    /// Stable platform app identifier (macOS bundle ID e.g. `com.apple.TextEdit`,
    /// Linux desktop/app ID, Windows executable identity).
    pub app_id: String,
    /// Human-readable application name for approval prompts.
    pub app_name: String,
    /// OS process identifier for exact live-process binding.
    pub pid: u32,
}

/// Platform-verified window identity and bounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Platform-native window handle / CGWindowID.
    pub window_id: u64,
    /// Owning application identity.
    pub app: AppIdentity,
    /// Window title (bounded; untrusted application text).
    pub title: String,
    /// Window bounds in global logical points.
    pub bounds: LogicalRect,
    /// Display index owning the majority of this window.
    pub display_index: u32,
    /// Whether this window is currently frontmost / keyboard-focused.
    pub is_focused: bool,
}

/// Stable reference to one accessibility element inside a specific window.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AxElementRef {
    /// Owning window ID.
    pub window_id: u64,
    /// Owning process ID.
    pub pid: u32,
    /// Deterministic path/handle hash within the window's AX tree.
    pub element_id: String,
    /// Platform AX role (e.g. `AXButton`, `AXTextField`).
    pub role: String,
    /// Optional AX subrole (e.g. `AXSecureTextField`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    /// Optional human-readable label/title for approval display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One node in an inspected accessibility tree.
///
/// **Secure-field suppression invariant (RFC #6909):** whenever `is_secure` is
/// `true` (e.g. `AXSecureTextField` / password input), `value` MUST be `None`
/// and the sidecar must never read or transmit the field's text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxNode {
    pub element: AxElementRef,
    pub bounds: Option<LogicalRect>,
    pub enabled: bool,
    pub focused: bool,
    /// True when the OS marks this control as a password/secure entry field.
    pub is_secure: bool,
    /// Bounded non-sensitive value preview; ALWAYS `None` when `is_secure` is
    /// `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Supported semantic AX actions (e.g. `AXPress`, `AXConfirm`, `AXSetValue`).
    #[serde(default)]
    pub actions: Vec<String>,
    /// Child nodes (bounded by `max_depth` and `max_nodes`).
    #[serde(default)]
    pub children: Vec<AxNode>,
}

/// Supported semantic accessibility actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AxActionKind {
    /// Invoke the control's primary press/click action (macOS `AXPress`).
    Press,
    /// Confirm a dialog or input (macOS `AXConfirm`).
    Confirm,
    /// Focus the control (macOS `AXFocused = true`).
    Focus,
    /// Set text value on a non-secure editable element (macOS `AXValue`).
    SetValue { value: String },
}

// ── Input Primitives ─────────────────────────────────────────────────

/// Mouse button for pointer actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Modifier keys held during a key chord.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Modifiers {
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
}

/// Platform-independent key identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum KeyCode {
    Char(char),
    Return,
    Escape,
    Tab,
    Space,
    BackSpace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}

/// Parsed key chord (one non-modifier key + modifiers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub key: KeyCode,
    #[serde(default)]
    pub modifiers: Modifiers,
}

// ── Execution-Time Revalidation & Bounded Mutation Actions ───────────

/// Preconditions the sidecar MUST re-verify against live OS state immediately
/// before emitting any accessibility or synthetic input event (RFC #6909
/// execution-time revalidation).
///
/// Any mismatch must abort with [`ProtocolErrorCode::TargetDrift`] and emit
/// zero OS events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevalidationPrecondition {
    /// Expected sidecar process incarnation; fails closed after sidecar restart.
    pub expected_generation_id: String,
    /// Expected target application bundle/app ID.
    pub expected_app_id: String,
    /// Expected owning process ID.
    pub expected_pid: u32,
    /// Expected target window ID.
    pub expected_window_id: u64,
    /// Expected display index.
    pub expected_display_index: u32,
    /// Expected window bounds (tolerance in logical points applied by sidecar
    /// only if explicitly zero-drift or within `bounds_tolerance_pts`).
    pub expected_window_bounds: LogicalRect,
    /// Maximum allowed position/size drift in logical points (default `0.0` =
    /// exact match).
    #[serde(default)]
    pub bounds_tolerance_pts: f64,
    /// Require the expected window to be frontmost/focused at execution time.
    pub require_focused: bool,
    /// For semantic AX actions, the expected element identity and bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_element: Option<AxElementRef>,
    /// For coordinate fallbacks, require that the top-most window under every
    /// target point still equals `expected_window_id` and `expected_pid`.
    #[serde(default)]
    pub verify_window_under_point: bool,
    /// Audit correlation: hex digest of the consumed RFC #7155
    /// `ActionFingerprint` (for correlation only; the sidecar never grants
    /// approval itself).
    pub action_fingerprint_hex: String,
    /// Hard upper bound on low-level driver events this single approved action
    /// may emit (bounded approval unit per RFC #6909).
    pub max_events: u32,
    /// Hard execution deadline in milliseconds.
    pub max_duration_ms: u64,
}

/// Low-level pointer mutation payload (coordinate fallback path).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PointerAction {
    Move {
        point: LogicalPoint,
    },
    Click {
        point: LogicalPoint,
        button: MouseButton,
        clicks: u8,
    },
    Drag {
        from: LogicalPoint,
        to: LogicalPoint,
        button: MouseButton,
        steps: u32,
    },
    Scroll {
        point: LogicalPoint,
        delta_x: i32,
        delta_y: i32,
    },
}

/// Keyboard mutation payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum KeyboardAction {
    /// Type UTF-8 text using layout-independent Unicode input so non-US
    /// keyboard layouts (QWERTZ/AZERTY/IME) do not corrupt characters.
    TypeText { text: String },
    /// Press a single key chord (e.g. `cmd+s`).
    PressKey { chord: KeyChord },
}

// ── Capabilities & Permission Status ─────────────────────────────────

/// Permission readiness reported by the sidecar during [`Request::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionStatus {
    pub screen_recording_granted: bool,
    pub accessibility_granted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

/// Platform capability advertisement returned by [`ResponsePayload::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarCapabilities {
    pub platform: String,
    pub supports_ax_tree: bool,
    pub supports_ax_actions: bool,
    pub supports_secure_field_suppression: bool,
    pub supports_screenshot_masking: bool,
    pub supports_coordinate_input: bool,
    pub supports_unicode_typing: bool,
}

// ── Request / Response Envelopes ─────────────────────────────────────

/// Authenticated request envelope sent from ZeroClaw to the sidecar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// Monotonic client-chosen request correlation ID (also used by `Cancel`).
    pub request_id: u64,
    /// Ephemeral 256-bit session token established during `Hello`.
    pub session_token: String,
    /// Sidecar generation ID learned from `ResponsePayload::Hello`.
    /// Must be `None` only on `Request::Hello` and `Some(...)` on every
    /// subsequent call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    pub request: Request,
}

/// Typed desktop protocol operations (`zeroclaw.desktop.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// First message on a new sidecar pipe: negotiates version and binds the
    /// private session token.
    Hello {
        protocol_version: String,
        client_pid: u32,
    },
    /// Cooperatively cancel an in-flight request (`request_id` to cancel).
    /// An interrupted drag must always post button-up before returning.
    Cancel {
        target_request_id: u64,
    },
    /// Cleanly terminate the sidecar process.
    Shutdown,

    // ── Read-only observation ────────────────────────────────────────
    ListDisplays,
    ListWindows {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_index: Option<u32>,
        /// Optional exact app-ID allowlist filter; empty means sidecar returns
        /// only window metadata permitted by caller policy.
        #[serde(default)]
        allowed_app_ids: Vec<String>,
    },
    /// Identify the live application, window, and optional AX element under a
    /// logical desktop point (used before approval to bind target identity).
    ResolvePointTarget {
        point: LogicalPoint,
    },
    /// Identify the currently focused application/window/element (used before
    /// approving `type` or `key` actions).
    ResolveFocusedTarget,
    /// Inspect a bounded slice of a window's accessibility tree, suppressing
    /// secure/password field values.
    InspectAxTree {
        window_id: u64,
        pid: u32,
        max_depth: u8,
        max_nodes: u32,
    },
    /// Capture a display or window screenshot as PNG bytes (base64), masking
    /// any detected secure/password field bounding rects before returning.
    CaptureScreenshot {
        display_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u64>,
        /// Always `true` in production; sidecar blacks out detected
        /// `AXSecureTextField` regions prior to PNG encoding.
        mask_secure_fields: bool,
        timeout_ms: u64,
    },

    // ── Mutating actions (always precondition-guarded) ───────────────
    /// Primary path: invoke an accessibility action on a resolved element.
    ExecuteAxAction {
        target: AxElementRef,
        action: AxActionKind,
        precondition: RevalidationPrecondition,
    },
    /// Fallback path: emit bounded pointer events after live revalidation.
    ExecutePointerAction {
        action: PointerAction,
        precondition: RevalidationPrecondition,
    },
    /// Emit bounded keyboard events after live revalidation.
    ExecuteKeyboardAction {
        action: KeyboardAction,
        precondition: RevalidationPrecondition,
    },
}

/// Response envelope sent from the sidecar back to ZeroClaw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub request_id: u64,
    pub generation_id: String,
    pub result: ResponseResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResponseResult {
    Ok { payload: Box<ResponsePayload> },
    Err { error: ProtocolError },
}

/// Typed success payloads corresponding to [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponsePayload {
    Hello {
        protocol_version: String,
        generation_id: String,
        capabilities: SidecarCapabilities,
        permissions: PermissionStatus,
    },
    Ack,
    Displays {
        displays: Vec<DisplayInfo>,
    },
    Windows {
        windows: Vec<WindowInfo>,
    },
    ResolvedTarget {
        window: WindowInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        element: Option<AxElementRef>,
        /// True if the resolved element is a secure/password input field.
        #[serde(default)]
        is_secure_field: bool,
    },
    AxTree {
        window: WindowInfo,
        root: AxNode,
        truncated: bool,
        suppressed_secure_fields: u32,
    },
    Screenshot {
        /// Base64-encoded PNG bytes (with secure fields already masked).
        png_base64: String,
        display: DisplayInfo,
        /// Snapshot of the focused window at capture time for audit/binding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focused_window: Option<WindowInfo>,
        /// Number of secure-field rectangles masked out of the PNG.
        masked_secure_regions: u32,
    },
    MutationReceipt {
        /// Number of low-level OS events actually emitted (always `<= max_events`).
        events_emitted: u32,
        /// Duration of the OS execution phase in milliseconds.
        duration_ms: u64,
    },
}

/// Structured, fail-closed error codes returned by the sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolErrorCode {
    UnsupportedVersion,
    AuthenticationFailed,
    GenerationMismatch,
    PermissionDenied,
    UnsupportedOperation,
    InvalidRequest,
    TargetNotFound,
    /// Precondition failed immediately before mutation (app, window, element,
    /// focus, or bounds drifted); zero OS events were emitted.
    TargetDrift,
    /// Attempted to read or act unsafely on a secure/password field.
    SecureFieldBlocked,
    Cancelled,
    Timeout,
    CaptureFailed,
    InputFailed,
    InternalError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: ProtocolErrorCode,
    pub message: String,
    /// When `true`, the sidecar guarantees zero OS input events were posted
    /// before failing.
    pub zero_side_effects: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_request_and_response_round_trip_ndjson() {
        let req = RequestEnvelope {
            request_id: 1,
            session_token: "a".repeat(64),
            generation_id: None,
            request: Request::Hello {
                protocol_version: PROTOCOL_VERSION.to_string(),
                client_pid: 12345,
            },
        };
        let encoded = encode_frame(&req).expect("encode hello");
        assert!(encoded.ends_with('\n'));
        assert!(!encoded[..encoded.len() - 1].contains('\n'));
        let decoded: RequestEnvelope = decode_frame(&encoded).expect("decode hello");
        assert_eq!(decoded, req);

        let resp = ResponseEnvelope {
            request_id: 1,
            generation_id: "gen-0001".to_string(),
            result: ResponseResult::Ok {
                payload: Box::new(ResponsePayload::Hello {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    generation_id: "gen-0001".to_string(),
                    capabilities: SidecarCapabilities {
                        platform: "macos".to_string(),
                        supports_ax_tree: true,
                        supports_ax_actions: true,
                        supports_secure_field_suppression: true,
                        supports_screenshot_masking: true,
                        supports_coordinate_input: true,
                        supports_unicode_typing: true,
                    },
                    permissions: PermissionStatus {
                        screen_recording_granted: true,
                        accessibility_granted: true,
                        guidance: None,
                    },
                }),
            },
        };
        let resp_line = encode_frame(&resp).expect("encode resp");
        let resp_decoded: ResponseEnvelope = decode_frame(&resp_line).expect("decode resp");
        assert_eq!(resp_decoded, resp);
    }

    #[test]
    fn decode_rejects_oversized_and_empty_frames() {
        assert!(matches!(
            decode_frame::<RequestEnvelope>("   \n"),
            Err(FrameError::EmptyFrame)
        ));

        let oversized = "x".repeat(MAX_FRAME_BYTES + 1);
        assert!(matches!(
            decode_frame::<RequestEnvelope>(&oversized),
            Err(FrameError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn mutation_requests_carry_revalidation_precondition() {
        let precondition = RevalidationPrecondition {
            expected_generation_id: "gen-1".to_string(),
            expected_app_id: "com.apple.TextEdit".to_string(),
            expected_pid: 4242,
            expected_window_id: 99,
            expected_display_index: 0,
            expected_window_bounds: LogicalRect {
                x: 100.0,
                y: 100.0,
                width: 800.0,
                height: 600.0,
            },
            bounds_tolerance_pts: 0.0,
            require_focused: true,
            expected_element: Some(AxElementRef {
                window_id: 99,
                pid: 4242,
                element_id: "ax:0/1/3".to_string(),
                role: "AXButton".to_string(),
                subrole: None,
                title: Some("Save".to_string()),
            }),
            verify_window_under_point: false,
            action_fingerprint_hex: "0".repeat(64),
            max_events: 1,
            max_duration_ms: 5_000,
        };

        let ax_req = RequestEnvelope {
            request_id: 7,
            session_token: "tok".to_string(),
            generation_id: Some("gen-1".to_string()),
            request: Request::ExecuteAxAction {
                target: precondition.expected_element.clone().unwrap(),
                action: AxActionKind::Press,
                precondition: precondition.clone(),
            },
        };
        let line = encode_frame(&ax_req).expect("encode ax");
        let parsed: RequestEnvelope = decode_frame(&line).expect("decode ax");
        assert_eq!(parsed, ax_req);

        let drift_err = ResponseEnvelope {
            request_id: 7,
            generation_id: "gen-1".to_string(),
            result: ResponseResult::Err {
                error: ProtocolError {
                    code: ProtocolErrorCode::TargetDrift,
                    message: "focused window changed before execution".to_string(),
                    zero_side_effects: true,
                },
            },
        };
        let err_line = encode_frame(&drift_err).expect("encode drift");
        let parsed_err: ResponseEnvelope = decode_frame(&err_line).expect("decode drift");
        assert_eq!(parsed_err, drift_err);
    }

    #[test]
    fn logical_rect_validates_bounds_and_containment() {
        let rect = LogicalRect {
            x: -1440.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        assert!(rect.is_valid());
        assert!(rect.contains_point(LogicalPoint {
            x: -720.0,
            y: 450.0
        }));
        assert!(!rect.contains_point(LogicalPoint { x: 1.0, y: 450.0 }));

        let bad = LogicalRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 100.0,
        };
        assert!(!bad.is_valid());
        assert!(!bad.contains_point(LogicalPoint { x: 0.0, y: 50.0 }));
    }
}
