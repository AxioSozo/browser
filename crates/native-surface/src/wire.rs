//! engine-surface-v2 wire codec (contracts/engine-surface-v2.md §5).
//!
//! Platform-neutral and free of `unsafe`. Every message is a 16-byte header plus a body
//! with an exact, little-endian layout. Decoding is strict and canonical: reserved bytes
//! and padding must be zero, enums must be in range, lengths must be exact, so for every
//! accepted input `encode(decode(x)) == x` (checked by the property tests). Handles
//! (Mach port descriptors, SCM_RIGHTS descriptors) travel out of band; this module only
//! says how many a message must carry ([`expected_handles`]).

use std::fmt;

/// `b"AXS2"` read as a little-endian u32.
pub const MAGIC: u32 = u32::from_le_bytes(*b"AXS2");
pub const VERSION_MAJOR: u16 = 2;
pub const VERSION_MINOR: u16 = 0;
pub const HEADER_LEN: usize = 16;
/// Header plus body, all message kinds.
pub const MAX_MESSAGE: usize = 4096;
pub const TOKEN_LEN: usize = 32;
pub const MAX_DAMAGE: usize = 16;
pub const MAX_PLANES: usize = 4;
pub const MAX_IME_TEXT: usize = 1024;
pub const MAX_KEY_TEXT: usize = 4;
pub const MAX_UNDERLINES: usize = 16;
/// Physical pixels per side of any buffer (and logical pixels per side of a view).
pub const MAX_DIMENSION: u32 = 8192;
/// Bytes of one registered buffer (all planes).
pub const MAX_BUFFER_BYTES: u64 = 256 << 20;
/// Device scale in 1/120 units (as Wayland's fractional-scale-v1): 1x..8x.
pub const MIN_SCALE_120: u32 = 120;
pub const MAX_SCALE_120: u32 = 960;
/// Pointer coordinates: logical pixels in 1/256 units, |v| <= 16384 px.
pub const MAX_COORD_256: i32 = 16384 * 256;
/// Wheel deltas: |v| <= 4096 px (engine-stream-v1 bound) in 1/256 units.
pub const MAX_WHEEL_256: i32 = 4096 * 256;
pub const MAX_CURSOR_DIMENSION: u32 = 128;

pub const FOURCC_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const FOURCC_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const FOURCC_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
pub const FOURCC_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
pub const MODIFIER_LINEAR: u64 = 0;

/// FRAME flags.
pub const FRAME_ACQUIRE_FENCE: u8 = 1;
pub const FRAME_OPAQUE: u8 = 2;
/// RELEASE flags.
pub const RELEASE_FENCE: u8 = 1;
/// BEGIN_FRAME flags: repaint the whole content with full damage, ignoring buffer age
/// (sent when the shell lost a held frame or needs a frame of a new document).
pub const BEGIN_FRAME_REPAINT: u32 = 1;
/// BEGIN_FRAME `interval_ns` range: 1 ms (1000 Hz) .. 1 s (1 Hz, the lowest frame_rate).
pub const MIN_TICK_INTERVAL_NS: u32 = 1_000_000;
pub const MAX_TICK_INTERVAL_NS: u32 = 1_000_000_000;
/// TARGET_CONFIG flags.
pub const CONFIG_VISIBLE: u8 = 1;
pub const CONFIG_FOCUSED: u8 = 2;
pub const CONFIG_OCCLUDED: u8 = 4;
/// Modifier bits (shift, control, alt, meta/command, caps lock, num lock, fn, AltGr).
pub const MODIFIERS_MASK: u32 = 0xff;
/// W3C `buttons` bits: left, right, middle, back, forward.
pub const BUTTONS_MASK: u16 = 0x1f;
/// CONNECT/CONNECTED capability bits defined by v2.0.
pub const CAP_EXTERNAL_BEGIN_FRAME: u64 = 1;
pub const CAP_POPUP_SURFACES: u64 = 2;
pub const CAP_CUSTOM_CURSOR: u64 = 4;
pub const CAP_IME: u64 = 8;
pub const CAP_DRAG: u64 = 16;
pub const CAP_ACQUIRE_FENCES: u64 = 32;
pub const CAP_RELEASE_FENCES: u64 = 64;
pub const CAPS_MASK: u64 = 0x7f;
/// Remote-layer mode (contract §17a.1): the host publishes a layer tree, and this channel
/// carries size, input and the state that answers input, never buffers or frames. Not a
/// negotiable capability: it must equal the slot's presentation, or the shell refuses the
/// host (`wrong_presentation`). Outside [`CAPS_MASK`], which is the set of frame-mode
/// capabilities a shell may agree to.
pub const CAP_REMOTE_LAYER: u64 = 128;
/// Every capability bit v2 defines (the decoder refuses any other).
pub const WIRE_CAPS_MASK: u64 = CAPS_MASK | CAP_REMOTE_LAYER;

/// A stable, short reason code; it becomes `error {code:"surface_failed", reason}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WireError(pub &'static str);

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for WireError {}

pub type Result<T> = std::result::Result<T, WireError>;

fn err<T>(reason: &'static str) -> Result<T> {
    Err(WireError(reason))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u16)]
pub enum Kind {
    // host -> shell
    Connect = 0x0001,
    Heartbeat = 0x0002,
    BufferAdd = 0x0010,
    BufferRemove = 0x0011,
    Frame = 0x0012,
    SurfaceHide = 0x0013,
    Cursor = 0x0020,
    TextInput = 0x0021,
    InputAck = 0x0022,
    // shell -> host
    Connected = 0x8001,
    Release = 0x8010,
    BeginFrame = 0x8011,
    TargetConfig = 0x8012,
    Pointer = 0x8020,
    Wheel = 0x8021,
    Key = 0x8022,
    Gesture = 0x8023,
    ImeSetComposition = 0x8030,
    ImeCommit = 0x8031,
    ImeFinish = 0x8032,
    ImeCancel = 0x8033,
    Drag = 0x8040,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    HostToShell,
    ShellToHost,
}

impl Kind {
    pub const ALL: [Kind; 22] = [
        Kind::Connect,
        Kind::Heartbeat,
        Kind::BufferAdd,
        Kind::BufferRemove,
        Kind::Frame,
        Kind::SurfaceHide,
        Kind::Cursor,
        Kind::TextInput,
        Kind::InputAck,
        Kind::Connected,
        Kind::Release,
        Kind::BeginFrame,
        Kind::TargetConfig,
        Kind::Pointer,
        Kind::Wheel,
        Kind::Key,
        Kind::Gesture,
        Kind::ImeSetComposition,
        Kind::ImeCommit,
        Kind::ImeFinish,
        Kind::ImeCancel,
        Kind::Drag,
    ];

    pub fn from_u16(value: u16) -> Option<Kind> {
        Kind::ALL.iter().copied().find(|kind| *kind as u16 == value)
    }

    pub fn direction(self) -> Direction {
        if (self as u16) & 0x8000 == 0 {
            Direction::HostToShell
        } else {
            Direction::ShellToHost
        }
    }

    /// Exact body length of fixed-size kinds; `None` for variable kinds.
    pub fn fixed_body_len(self) -> Option<usize> {
        Some(match self {
            Kind::Connect => 48,
            Kind::Heartbeat => 16,
            Kind::BufferAdd => 80,
            Kind::BufferRemove => 16,
            Kind::Frame | Kind::ImeSetComposition | Kind::ImeCommit => return None,
            Kind::SurfaceHide => 16,
            Kind::Cursor => 40,
            Kind::TextInput => 48,
            Kind::InputAck => 24,
            Kind::Connected => 16,
            Kind::Release => 24,
            Kind::BeginFrame => 32,
            Kind::TargetConfig => 32,
            Kind::Pointer | Kind::Wheel | Kind::Key | Kind::Gesture | Kind::Drag => 56,
            Kind::ImeFinish => 32,
            Kind::ImeCancel => 24,
        })
    }
}

macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $value:expr),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u8)]
        pub enum $name { $($variant = $value),+ }
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            fn decode(value: u8, reason: &'static str) -> Result<$name> {
                match value {
                    $($value => Ok($name::$variant),)+
                    _ => err(reason),
                }
            }
        }
    };
}

wire_enum!(Role { Content = 1, Popup = 2, Cursor = 3 });
wire_enum!(Storage { IoSurface = 1, DmaBuf = 2, Shm = 3 });
wire_enum!(PointerKind { Move = 1, Down = 2, Up = 3, Enter = 4, Leave = 5, Cancel = 6 });
wire_enum!(Button { None = 0, Left = 1, Middle = 2, Right = 3, Back = 4, Forward = 5 });
wire_enum!(PointerType { Mouse = 1, Pen = 2, Touch = 3 });
wire_enum!(DeltaMode { Pixel = 0, Line = 1, Page = 2 });
wire_enum!(Phase { None = 0, MayBegin = 1, Began = 2, Changed = 3, Stationary = 4, Ended = 5, Cancelled = 6 });
wire_enum!(KeyKind { Down = 1, Up = 2, Repeat = 3 });
wire_enum!(GestureKind { Pinch = 1, Rotate = 2, SmartZoom = 3 });
wire_enum!(GesturePhase { Began = 1, Changed = 2, Ended = 3, Cancelled = 4 });
wire_enum!(DragKind { Enter = 1, Over = 2, Leave = 3, Drop = 4 });
wire_enum!(TextMode { None = 0, Text = 1, Password = 2, Number = 3, Email = 4, Url = 5, Tel = 6, Search = 7 });
wire_enum!(Verdict { NotConsumed = 0, Consumed = 1, Dropped = 2 });
wire_enum!(UnderlineStyle { Thin = 0, Thick = 1, Dotted = 2 });

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ColorSpace {
    Srgb = 1,
    DisplayP3 = 2,
}
impl ColorSpace {
    pub const ALL: &'static [ColorSpace] = &[ColorSpace::Srgb, ColorSpace::DisplayP3];
    fn decode(value: u16) -> Result<ColorSpace> {
        match value {
            1 => Ok(ColorSpace::Srgb),
            2 => Ok(ColorSpace::DisplayP3),
            _ => err("bad_color_space"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum AlphaMode {
    Premultiplied = 1,
    Opaque = 2,
}
impl AlphaMode {
    pub const ALL: &'static [AlphaMode] = &[AlphaMode::Premultiplied, AlphaMode::Opaque];
    fn decode(value: u16) -> Result<AlphaMode> {
        match value {
            1 => Ok(AlphaMode::Premultiplied),
            2 => Ok(AlphaMode::Opaque),
            _ => err("bad_alpha_mode"),
        }
    }
}

/// CSS cursor keywords in this order (0 = `auto` ... 35 = `zoom-out`).
pub const CURSOR_KEYWORDS: [&str; 36] = [
    "auto",
    "default",
    "none",
    "context-menu",
    "help",
    "pointer",
    "progress",
    "wait",
    "cell",
    "crosshair",
    "text",
    "vertical-text",
    "alias",
    "copy",
    "move",
    "no-drop",
    "not-allowed",
    "grab",
    "grabbing",
    "all-scroll",
    "col-resize",
    "row-resize",
    "n-resize",
    "e-resize",
    "s-resize",
    "w-resize",
    "ne-resize",
    "nw-resize",
    "se-resize",
    "sw-resize",
    "ew-resize",
    "ns-resize",
    "nesw-resize",
    "nwse-resize",
    "zoom-in",
    "zoom-out",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Plane {
    pub offset: u32,
    pub stride: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connect {
    pub token: [u8; TOKEN_LEN],
    pub host_pid: u32,
    pub version_major: u16,
    pub version_minor: u16,
    pub capabilities: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heartbeat {
    pub sequence: u64,
    pub host_time_ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferAdd {
    pub target: u64,
    pub total_bytes: u64,
    pub modifier: u64,
    pub buffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub role: Role,
    pub storage: Storage,
    pub plane_count: u8,
    pub color: ColorSpace,
    pub alpha: AlphaMode,
    pub planes: [Plane; MAX_PLANES],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferRemove {
    pub target: u64,
    pub buffer_id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub target: u64,
    pub frame_id: u64,
    pub document_generation: u64,
    pub navigation_generation: u64,
    pub begin_frame_seq: u64,
    pub input_seq: u64,
    pub paint_time_ns: u64,
    pub send_time_ns: u64,
    pub identity: u32,
    pub buffer_id: u32,
    pub config_seq: u32,
    pub role: Role,
    pub flags: u8,
    pub content_width: u32,
    pub content_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_120: u32,
    pub popup_x: i32,
    pub popup_y: i32,
    pub damage: Vec<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceHide {
    pub target: u64,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub target: u64,
    pub document_generation: u64,
    pub buffer_id: u32,
    pub kind: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Size of the cursor image in the top-left corner of the cursor buffer (physical px,
    /// 1..=128); 0 × 0 for a keyword cursor. A host keeps its cursor buffers at the largest
    /// size and repaints them, so a page that changes its cursor image never makes the
    /// host register buffers (contract §10).
    pub width: u16,
    pub height: u16,
    pub scale_120: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextInput {
    pub target: u64,
    pub document_generation: u64,
    pub input_seq: u64,
    pub caret: Rect,
    pub mode: TextMode,
    pub composing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputAck {
    pub target: u64,
    pub input_seq: u64,
    pub verdict: Verdict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connected {
    pub version_major: u16,
    pub version_minor: u16,
    pub capabilities: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub target: u64,
    pub frame_id: u64,
    pub buffer_id: u32,
    pub flags: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeginFrame {
    pub target: u64,
    pub sequence: u64,
    pub frame_time_ns: u64,
    pub interval_ns: u32,
    /// [`BEGIN_FRAME_REPAINT`].
    pub flags: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetConfig {
    pub target: u64,
    pub config_seq: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_120: u32,
    pub color: ColorSpace,
    pub flags: u8,
    pub frame_rate: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub timestamp_ns: u64,
    pub x_256: i32,
    pub y_256: i32,
    pub modifiers: u32,
    pub buttons: u16,
    pub pointer_id: u16,
    pub pressure: u16,
    pub kind: PointerKind,
    pub button: Button,
    pub pointer_type: PointerType,
    pub click_count: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wheel {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub timestamp_ns: u64,
    pub x_256: i32,
    pub y_256: i32,
    pub dx_256: i32,
    pub dy_256: i32,
    pub modifiers: u32,
    pub delta_mode: DeltaMode,
    pub phase: Phase,
    pub momentum_phase: Phase,
    pub precise: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub timestamp_ns: u64,
    pub modifiers: u32,
    /// W3C `code` as a USB HID usage: page << 16 | usage (page 0, 0x07 or 0x0C).
    pub code: u32,
    pub native_code: u32,
    pub kind: KeyKind,
    pub text: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gesture {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub timestamp_ns: u64,
    pub x_256: i32,
    pub y_256: i32,
    pub modifiers: u32,
    pub magnification_65536: i32,
    pub rotation_mdeg: i32,
    pub kind: GestureKind,
    pub phase: GesturePhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Underline {
    pub start: u16,
    pub end: u16,
    pub style: UnderlineStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeSetComposition {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    /// (start, end) UTF-16 offsets in the focused field, or `None` (wire: -1, -1).
    pub replacement: Option<(i32, i32)>,
    pub selection_start: u16,
    pub selection_end: u16,
    pub text: Vec<u16>,
    pub underlines: Vec<Underline>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeCommit {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub replacement: Option<(i32, i32)>,
    pub relative_cursor: i32,
    pub text: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeFinish {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub keep_selection: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeCancel {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drag {
    pub target: u64,
    pub input_seq: u64,
    /// The document the user saw when the shell sent this input (the host drops input
    /// aimed at a document that is no longer current).
    pub document_generation: u64,
    pub timestamp_ns: u64,
    pub x_256: i32,
    pub y_256: i32,
    pub modifiers: u32,
    pub drag_id: u32,
    pub kind: DragKind,
    pub allowed_ops: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Connect(Connect),
    Heartbeat(Heartbeat),
    BufferAdd(BufferAdd),
    BufferRemove(BufferRemove),
    Frame(Frame),
    SurfaceHide(SurfaceHide),
    Cursor(Cursor),
    TextInput(TextInput),
    InputAck(InputAck),
    Connected(Connected),
    Release(Release),
    BeginFrame(BeginFrame),
    TargetConfig(TargetConfig),
    Pointer(Pointer),
    Wheel(Wheel),
    Key(Key),
    Gesture(Gesture),
    ImeSetComposition(ImeSetComposition),
    ImeCommit(ImeCommit),
    ImeFinish(ImeFinish),
    ImeCancel(ImeCancel),
    Drag(Drag),
}

impl Msg {
    pub fn kind(&self) -> Kind {
        match self {
            Msg::Connect(_) => Kind::Connect,
            Msg::Heartbeat(_) => Kind::Heartbeat,
            Msg::BufferAdd(_) => Kind::BufferAdd,
            Msg::BufferRemove(_) => Kind::BufferRemove,
            Msg::Frame(_) => Kind::Frame,
            Msg::SurfaceHide(_) => Kind::SurfaceHide,
            Msg::Cursor(_) => Kind::Cursor,
            Msg::TextInput(_) => Kind::TextInput,
            Msg::InputAck(_) => Kind::InputAck,
            Msg::Connected(_) => Kind::Connected,
            Msg::Release(_) => Kind::Release,
            Msg::BeginFrame(_) => Kind::BeginFrame,
            Msg::TargetConfig(_) => Kind::TargetConfig,
            Msg::Pointer(_) => Kind::Pointer,
            Msg::Wheel(_) => Kind::Wheel,
            Msg::Key(_) => Kind::Key,
            Msg::Gesture(_) => Kind::Gesture,
            Msg::ImeSetComposition(_) => Kind::ImeSetComposition,
            Msg::ImeCommit(_) => Kind::ImeCommit,
            Msg::ImeFinish(_) => Kind::ImeFinish,
            Msg::ImeCancel(_) => Kind::ImeCancel,
            Msg::Drag(_) => Kind::Drag,
        }
    }
}

/// One decoded message with its per-direction sequence number (1, 2, 3, ...; a u64 so a
/// channel never wraps: 2^64 messages at 10^6/s is 584,000 years).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub seq: u64,
    pub msg: Msg,
}

/// Which handle transport the channel uses; decides the handle counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    /// Mach port descriptors (macOS).
    Mach,
    /// SCM_RIGHTS file descriptors (Linux).
    Fd,
}

/// Number of out-of-band handles a decoded message must carry, exactly.
pub fn expected_handles(msg: &Msg, platform: Platform) -> Result<usize> {
    Ok(match (msg, platform) {
        (Msg::Connect(_), Platform::Mach) => 1, // send right to the host's reply port
        // Send right to the channel's private port: after CONNECTED the host never sends
        // to the public (bootstrap-registered) port again (§3.1).
        (Msg::Connected(_), Platform::Mach) => 1,
        (Msg::BufferAdd(add), Platform::Mach) => match add.storage {
            Storage::IoSurface => 1,
            _ => return err("storage_not_on_platform"),
        },
        (Msg::BufferAdd(add), Platform::Fd) => match add.storage {
            Storage::DmaBuf => add.plane_count as usize,
            Storage::Shm => 1,
            Storage::IoSurface => return err("storage_not_on_platform"),
        },
        (Msg::Frame(frame), Platform::Fd) => usize::from(frame.flags & FRAME_ACQUIRE_FENCE != 0),
        (Msg::Frame(frame), Platform::Mach) => {
            if frame.flags & FRAME_ACQUIRE_FENCE != 0 {
                return err("fence_not_on_platform");
            }
            0
        }
        (Msg::Release(release), Platform::Fd) => usize::from(release.flags & RELEASE_FENCE != 0),
        (Msg::Release(release), Platform::Mach) => {
            if release.flags & RELEASE_FENCE != 0 {
                return err("fence_not_on_platform");
            }
            0
        }
        _ => 0,
    })
}

// ---------------------------------------------------------------------------------------
// Byte reader / writer

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(count).ok_or(WireError("length"))?;
        let slice = self.bytes.get(self.at..end).ok_or(WireError("truncated"))?;
        self.at = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn reserved(&mut self, count: usize) -> Result<()> {
        if self.take(count)?.iter().any(|byte| *byte != 0) {
            return err("reserved_not_zero");
        }
        Ok(())
    }
    fn utf16(&mut self, units: usize) -> Result<Vec<u16>> {
        let bytes = self.take(units * 2)?;
        let text: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        if char::decode_utf16(text.iter().copied()).any(|unit| unit.is_err()) {
            return err("bad_utf16");
        }
        Ok(text)
    }
    fn rect(&mut self) -> Result<Rect> {
        Ok(Rect { x: self.i32()?, y: self.i32()?, width: self.i32()?, height: self.i32()? })
    }
    fn end(&self) -> Result<()> {
        if self.at != self.bytes.len() {
            return err("trailing_bytes");
        }
        Ok(())
    }
}

/// Fixed-capacity output buffer; encoding never allocates.
pub struct Encoded {
    buf: [u8; MAX_MESSAGE],
    len: usize,
}

impl Encoded {
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    fn put(&mut self, bytes: &[u8]) {
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }
    fn u8(&mut self, value: u8) {
        self.put(&[value]);
    }
    fn u16(&mut self, value: u16) {
        self.put(&value.to_le_bytes());
    }
    fn u32(&mut self, value: u32) {
        self.put(&value.to_le_bytes());
    }
    fn i32(&mut self, value: i32) {
        self.put(&value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.put(&value.to_le_bytes());
    }
    fn zero(&mut self, count: usize) {
        for _ in 0..count {
            self.u8(0);
        }
    }
    fn utf16_padded(&mut self, text: &[u16]) {
        for unit in text {
            self.u16(*unit);
        }
        self.zero(pad8(text.len() * 2) - text.len() * 2);
    }
    fn rect(&mut self, rect: &Rect) {
        self.i32(rect.x);
        self.i32(rect.y);
        self.i32(rect.width);
        self.i32(rect.height);
    }
}

fn pad8(bytes: usize) -> usize {
    bytes.div_ceil(8) * 8
}

// ---------------------------------------------------------------------------------------
// Field checks shared by decode and validate

fn check_dimension(value: u32, reason: &'static str) -> Result<()> {
    if value == 0 || value > MAX_DIMENSION {
        return err(reason);
    }
    Ok(())
}

fn check_scale(scale_120: u32) -> Result<()> {
    if !(MIN_SCALE_120..=MAX_SCALE_120).contains(&scale_120) {
        return err("bad_scale");
    }
    Ok(())
}

fn check_coord(value: i32) -> Result<()> {
    if !(-MAX_COORD_256..=MAX_COORD_256).contains(&value) {
        return err("bad_coordinate");
    }
    Ok(())
}

fn check_modifiers(modifiers: u32) -> Result<()> {
    if modifiers & !MODIFIERS_MASK != 0 {
        return err("bad_modifiers");
    }
    Ok(())
}

fn check_nonzero(value: u64, reason: &'static str) -> Result<()> {
    if value == 0 {
        return err(reason);
    }
    Ok(())
}

/// A damage rectangle lies inside a `width` x `height` region (physical px).
pub fn rect_inside(rect: &Rect, width: u32, height: u32) -> bool {
    rect.x >= 0
        && rect.y >= 0
        && rect.width >= 1
        && rect.height >= 1
        && (rect.x as i64 + rect.width as i64) <= width as i64
        && (rect.y as i64 + rect.height as i64) <= height as i64
}

fn replacement(start: i32, end: i32) -> Result<Option<(i32, i32)>> {
    if start == -1 && end == -1 {
        return Ok(None);
    }
    if start < 0 || end < start || end > (1 << 20) {
        return err("bad_replacement_range");
    }
    Ok(Some((start, end)))
}

fn replacement_wire(value: Option<(i32, i32)>) -> (i32, i32) {
    value.unwrap_or((-1, -1))
}

fn bytes_per_pixel(fourcc: u32) -> Option<u32> {
    match fourcc {
        FOURCC_ARGB8888 | FOURCC_XRGB8888 | FOURCC_ABGR8888 | FOURCC_XBGR8888 => Some(4),
        _ => None,
    }
}

/// Smallest number of bytes a buffer with this layout needs (plane offset + stride*height).
pub fn required_bytes(add: &BufferAdd) -> Option<u64> {
    let mut required = 0u64;
    for plane in &add.planes[..add.plane_count as usize] {
        let end = (plane.offset as u64).checked_add((plane.stride as u64).checked_mul(add.height as u64)?)?;
        required = required.max(end);
    }
    Some(required)
}

fn validate_buffer_add(add: &BufferAdd) -> Result<()> {
    check_nonzero(add.target, "bad_target")?;
    if add.buffer_id == 0 {
        return err("bad_buffer_id");
    }
    check_dimension(add.width, "bad_width")?;
    check_dimension(add.height, "bad_height")?;
    let bpp = bytes_per_pixel(add.fourcc).ok_or(WireError("bad_format"))?;
    if add.role == Role::Cursor && (add.width > MAX_CURSOR_DIMENSION || add.height > MAX_CURSOR_DIMENSION) {
        return err("cursor_too_large");
    }
    let planes = add.plane_count as usize;
    if planes == 0 || planes > MAX_PLANES {
        return err("bad_plane_count");
    }
    match add.storage {
        Storage::DmaBuf => {
            if add.modifier == MODIFIER_LINEAR && planes != 1 {
                return err("bad_plane_count");
            }
        }
        Storage::IoSurface | Storage::Shm => {
            if add.modifier != MODIFIER_LINEAR || planes != 1 {
                return err("bad_modifier");
            }
        }
    }
    // An IOSurface has no offset into anything: its base address is the first row.
    if add.storage == Storage::IoSurface && add.planes[0].offset != 0 {
        return err("bad_plane_offset");
    }
    if add.planes[planes..].iter().any(|plane| *plane != Plane::default()) {
        return err("unused_plane_not_zero");
    }
    // Plane 0 of a linear layout: rows of at least width*bpp bytes, 4-byte aligned.
    // Tiled (non-linear) layouts are checked by the importer (EGL/Vulkan), never by
    // arithmetic here; the size bound below still holds for them.
    let first = add.planes[0];
    if add.modifier == MODIFIER_LINEAR
        && ((first.stride as u64) < add.width as u64 * bpp as u64 || !first.stride.is_multiple_of(4))
    {
        return err("bad_stride");
    }
    if add.planes[..planes].iter().any(|plane| plane.stride == 0) {
        return err("bad_stride");
    }
    let required = required_bytes(add).ok_or(WireError("bad_layout"))?;
    if add.total_bytes < required || add.total_bytes > MAX_BUFFER_BYTES || add.total_bytes == 0 {
        return err("bad_total_bytes");
    }
    Ok(())
}

fn validate_frame(frame: &Frame) -> Result<()> {
    check_nonzero(frame.target, "bad_target")?;
    check_nonzero(frame.frame_id, "bad_frame_id")?;
    if frame.buffer_id == 0 {
        return err("bad_buffer_id");
    }
    if frame.role == Role::Cursor {
        return err("bad_role");
    }
    if frame.flags & !(FRAME_ACQUIRE_FENCE | FRAME_OPAQUE) != 0 {
        return err("bad_flags");
    }
    check_dimension(frame.content_width, "bad_width")?;
    check_dimension(frame.content_height, "bad_height")?;
    check_dimension(frame.logical_width, "bad_logical_width")?;
    check_dimension(frame.logical_height, "bad_logical_height")?;
    check_scale(frame.scale_120)?;
    let limit = MAX_DIMENSION as i32;
    match frame.role {
        Role::Content if frame.popup_x != 0 || frame.popup_y != 0 => return err("bad_popup_position"),
        Role::Popup if !(-limit..=limit).contains(&frame.popup_x) || !(-limit..=limit).contains(&frame.popup_y) => {
            return err("bad_popup_position")
        }
        _ => {}
    }
    if frame.damage.len() > MAX_DAMAGE {
        return err("too_much_damage");
    }
    if frame.damage.iter().any(|rect| !rect_inside(rect, frame.content_width, frame.content_height)) {
        return err("bad_damage");
    }
    Ok(())
}

fn validate_utf16(text: &[u16]) -> Result<()> {
    if char::decode_utf16(text.iter().copied()).any(|unit| unit.is_err()) {
        return err("bad_utf16");
    }
    Ok(())
}

/// Stateless validation of every field; run by [`encode`] (debug) and [`decode`].
pub fn validate(msg: &Msg) -> Result<()> {
    match msg {
        Msg::Connect(value) => {
            if value.host_pid == 0 || value.host_pid > i32::MAX as u32 {
                return err("bad_pid");
            }
            if value.capabilities & !WIRE_CAPS_MASK != 0 {
                return err("bad_capabilities");
            }
        }
        Msg::Heartbeat(value) => check_nonzero(value.sequence, "bad_sequence")?,
        Msg::BufferAdd(value) => validate_buffer_add(value)?,
        Msg::BufferRemove(value) => {
            check_nonzero(value.target, "bad_target")?;
            if value.buffer_id == 0 {
                return err("bad_buffer_id");
            }
        }
        Msg::Frame(value) => validate_frame(value)?,
        Msg::SurfaceHide(value) => {
            check_nonzero(value.target, "bad_target")?;
            if value.role != Role::Popup {
                return err("bad_role");
            }
        }
        Msg::Cursor(value) => {
            check_nonzero(value.target, "bad_target")?;
            if value.kind as usize >= CURSOR_KEYWORDS.len() {
                return err("bad_cursor");
            }
            if value.buffer_id == 0 && (value.hotspot_x != 0 || value.hotspot_y != 0) {
                return err("bad_hotspot");
            }
            let custom = value.buffer_id != 0;
            let size_ok =
                |side: u16| if custom { (1..=MAX_CURSOR_DIMENSION).contains(&(side as u32)) } else { side == 0 };
            if !size_ok(value.width) || !size_ok(value.height) {
                return err("bad_cursor_size");
            }
            if value.hotspot_x as u32 >= MAX_CURSOR_DIMENSION || value.hotspot_y as u32 >= MAX_CURSOR_DIMENSION {
                return err("bad_hotspot");
            }
            check_scale(value.scale_120)?;
        }
        Msg::TextInput(value) => {
            check_nonzero(value.target, "bad_target")?;
            let caret = &value.caret;
            if caret.width < 0
                || caret.height < 0
                || [caret.x, caret.y, caret.width, caret.height].iter().any(|v| v.unsigned_abs() > MAX_DIMENSION * 2)
            {
                return err("bad_caret");
            }
        }
        Msg::InputAck(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
        }
        Msg::Connected(value) => {
            if value.capabilities & !WIRE_CAPS_MASK != 0 {
                return err("bad_capabilities");
            }
        }
        Msg::Release(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.frame_id, "bad_frame_id")?;
            if value.buffer_id == 0 {
                return err("bad_buffer_id");
            }
            if value.flags & !RELEASE_FENCE != 0 {
                return err("bad_flags");
            }
        }
        Msg::BeginFrame(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.sequence, "bad_sequence")?;
            // 1..1000 Hz, matching TARGET_CONFIG frame_rate 1..240 and faster displays.
            if !(MIN_TICK_INTERVAL_NS..=MAX_TICK_INTERVAL_NS).contains(&value.interval_ns) {
                return err("bad_interval");
            }
            if value.flags & !BEGIN_FRAME_REPAINT != 0 {
                return err("bad_flags");
            }
        }
        Msg::TargetConfig(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_dimension(value.logical_width, "bad_logical_width")?;
            check_dimension(value.logical_height, "bad_logical_height")?;
            check_scale(value.scale_120)?;
            if value.flags & !(CONFIG_VISIBLE | CONFIG_FOCUSED | CONFIG_OCCLUDED) != 0 {
                return err("bad_flags");
            }
            if value.frame_rate == 0 || value.frame_rate > 240 {
                return err("bad_frame_rate");
            }
        }
        Msg::Pointer(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            check_coord(value.x_256)?;
            check_coord(value.y_256)?;
            check_modifiers(value.modifiers)?;
            if value.buttons & !BUTTONS_MASK != 0 {
                return err("bad_buttons");
            }
            if value.click_count > 3 {
                return err("bad_click_count");
            }
            let pressed = matches!(value.kind, PointerKind::Down | PointerKind::Up);
            if pressed != (value.button != Button::None) {
                return err("bad_button");
            }
            if (value.click_count != 0) != pressed {
                return err("bad_click_count");
            }
        }
        Msg::Wheel(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            check_coord(value.x_256)?;
            check_coord(value.y_256)?;
            check_modifiers(value.modifiers)?;
            if value.dx_256.unsigned_abs() > MAX_WHEEL_256 as u32 || value.dy_256.unsigned_abs() > MAX_WHEEL_256 as u32
            {
                return err("bad_delta");
            }
        }
        Msg::Key(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            check_modifiers(value.modifiers)?;
            if !matches!(value.code >> 16, 0x00 | 0x07 | 0x0c) {
                return err("bad_key_code");
            }
            if value.text.len() > MAX_KEY_TEXT {
                return err("text_too_long");
            }
            if value.kind == KeyKind::Up && !value.text.is_empty() {
                return err("bad_key_text");
            }
            validate_utf16(&value.text)?;
        }
        Msg::Gesture(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            check_coord(value.x_256)?;
            check_coord(value.y_256)?;
            check_modifiers(value.modifiers)?;
            if value.magnification_65536.unsigned_abs() > 10 * 65536 {
                return err("bad_magnification");
            }
            if value.rotation_mdeg.unsigned_abs() > 360_000 {
                return err("bad_rotation");
            }
        }
        Msg::ImeSetComposition(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            if value.text.len() > MAX_IME_TEXT {
                return err("text_too_long");
            }
            validate_utf16(&value.text)?;
            let length = value.text.len() as u16;
            if value.selection_start > value.selection_end || value.selection_end > length {
                return err("bad_selection");
            }
            if value.underlines.len() > MAX_UNDERLINES {
                return err("too_many_underlines");
            }
            if value.underlines.iter().any(|u| u.start >= u.end || u.end > length) {
                return err("bad_underline");
            }
            if let Some((start, end)) = value.replacement {
                replacement(start, end)?;
            }
        }
        Msg::ImeCommit(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            if value.text.is_empty() || value.text.len() > MAX_IME_TEXT {
                return err("bad_text_length");
            }
            validate_utf16(&value.text)?;
            if value.relative_cursor.unsigned_abs() > 65536 {
                return err("bad_relative_cursor");
            }
            if let Some((start, end)) = value.replacement {
                replacement(start, end)?;
            }
        }
        Msg::ImeFinish(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
        }
        Msg::ImeCancel(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
        }
        Msg::Drag(value) => {
            check_nonzero(value.target, "bad_target")?;
            check_nonzero(value.input_seq, "bad_input_seq")?;
            check_nonzero(value.document_generation, "bad_document_generation")?;
            check_coord(value.x_256)?;
            check_coord(value.y_256)?;
            check_modifiers(value.modifiers)?;
            if value.drag_id == 0 {
                return err("bad_drag_id");
            }
            if value.allowed_ops > 7 {
                return err("bad_drag_ops");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Encode

/// Encodes one message. Fails only if the message itself is invalid (a sender bug), so a
/// peer never receives something the receiver would reject for stateless reasons.
pub fn encode(seq: u64, msg: &Msg) -> Result<Encoded> {
    validate(msg)?;
    if seq == 0 {
        return err("bad_seq");
    }
    let mut out = Encoded { buf: [0; MAX_MESSAGE], len: 0 };
    out.u32(MAGIC);
    out.u16(msg.kind() as u16);
    out.u16(0); // body length, patched below
    out.u64(seq);
    match msg {
        Msg::Connect(v) => {
            out.put(&v.token);
            out.u32(v.host_pid);
            out.u16(v.version_major);
            out.u16(v.version_minor);
            out.u64(v.capabilities);
        }
        Msg::Heartbeat(v) => {
            out.u64(v.sequence);
            out.u64(v.host_time_ns);
        }
        Msg::BufferAdd(v) => {
            out.u64(v.target);
            out.u64(v.total_bytes);
            out.u64(v.modifier);
            out.u32(v.buffer_id);
            out.u32(v.width);
            out.u32(v.height);
            out.u32(v.fourcc);
            out.u8(v.role as u8);
            out.u8(v.storage as u8);
            out.u8(v.plane_count);
            out.u8(0);
            out.u16(v.color as u16);
            out.u16(v.alpha as u16);
            for plane in &v.planes {
                out.u32(plane.offset);
                out.u32(plane.stride);
            }
        }
        Msg::BufferRemove(v) => {
            out.u64(v.target);
            out.u32(v.buffer_id);
            out.u32(0);
        }
        Msg::Frame(v) => {
            out.u64(v.target);
            out.u64(v.frame_id);
            out.u64(v.document_generation);
            out.u64(v.navigation_generation);
            out.u64(v.begin_frame_seq);
            out.u64(v.input_seq);
            out.u64(v.paint_time_ns);
            out.u64(v.send_time_ns);
            out.u32(v.identity);
            out.u32(v.buffer_id);
            out.u32(v.config_seq);
            out.u8(v.role as u8);
            out.u8(v.flags);
            out.u16(v.damage.len() as u16);
            out.u32(v.content_width);
            out.u32(v.content_height);
            out.u32(v.logical_width);
            out.u32(v.logical_height);
            out.u32(v.scale_120);
            out.u32(0);
            out.i32(v.popup_x);
            out.i32(v.popup_y);
            for rect in &v.damage {
                out.rect(rect);
            }
        }
        Msg::SurfaceHide(v) => {
            out.u64(v.target);
            out.u8(v.role as u8);
            out.zero(7);
        }
        Msg::Cursor(v) => {
            out.u64(v.target);
            out.u64(v.document_generation);
            out.u32(v.buffer_id);
            out.u16(v.kind);
            out.u16(v.hotspot_x);
            out.u16(v.hotspot_y);
            out.u16(v.width);
            out.u16(v.height);
            out.u16(0);
            out.u32(v.scale_120);
            out.u32(0);
        }
        Msg::TextInput(v) => {
            out.u64(v.target);
            out.u64(v.document_generation);
            out.u64(v.input_seq);
            out.rect(&v.caret);
            out.u8(v.mode as u8);
            out.u8(u8::from(v.composing));
            out.zero(6);
        }
        Msg::InputAck(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u8(v.verdict as u8);
            out.zero(7);
        }
        Msg::Connected(v) => {
            out.u16(v.version_major);
            out.u16(v.version_minor);
            out.u32(0);
            out.u64(v.capabilities);
        }
        Msg::Release(v) => {
            out.u64(v.target);
            out.u64(v.frame_id);
            out.u32(v.buffer_id);
            out.u8(v.flags);
            out.zero(3);
        }
        Msg::BeginFrame(v) => {
            out.u64(v.target);
            out.u64(v.sequence);
            out.u64(v.frame_time_ns);
            out.u32(v.interval_ns);
            out.u32(v.flags);
        }
        Msg::TargetConfig(v) => {
            out.u64(v.target);
            out.u32(v.config_seq);
            out.u32(v.logical_width);
            out.u32(v.logical_height);
            out.u32(v.scale_120);
            out.u16(v.color as u16);
            out.u8(v.flags);
            out.u8(0);
            out.u16(v.frame_rate);
            out.u16(0);
        }
        Msg::Pointer(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u64(v.timestamp_ns);
            out.i32(v.x_256);
            out.i32(v.y_256);
            out.u32(v.modifiers);
            out.u16(v.buttons);
            out.u16(v.pointer_id);
            out.u16(v.pressure);
            out.u8(v.kind as u8);
            out.u8(v.button as u8);
            out.u8(v.pointer_type as u8);
            out.u8(v.click_count);
            out.u16(0);
        }
        Msg::Wheel(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u64(v.timestamp_ns);
            out.i32(v.x_256);
            out.i32(v.y_256);
            out.i32(v.dx_256);
            out.i32(v.dy_256);
            out.u32(v.modifiers);
            out.u8(v.delta_mode as u8);
            out.u8(v.phase as u8);
            out.u8(v.momentum_phase as u8);
            out.u8(u8::from(v.precise));
        }
        Msg::Key(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u64(v.timestamp_ns);
            out.u32(v.modifiers);
            out.u32(v.code);
            out.u32(v.native_code);
            out.u8(v.kind as u8);
            out.u8(v.text.len() as u8);
            out.u16(0);
            for index in 0..MAX_KEY_TEXT {
                out.u16(v.text.get(index).copied().unwrap_or(0));
            }
        }
        Msg::Gesture(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u64(v.timestamp_ns);
            out.i32(v.x_256);
            out.i32(v.y_256);
            out.u32(v.modifiers);
            out.i32(v.magnification_65536);
            out.i32(v.rotation_mdeg);
            out.u8(v.kind as u8);
            out.u8(v.phase as u8);
            out.u16(0);
        }
        Msg::ImeSetComposition(v) => {
            let (start, end) = replacement_wire(v.replacement);
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.i32(start);
            out.i32(end);
            out.u16(v.text.len() as u16);
            out.u16(v.selection_start);
            out.u16(v.selection_end);
            out.u8(v.underlines.len() as u8);
            out.u8(0);
            out.utf16_padded(&v.text);
            for underline in &v.underlines {
                out.u16(underline.start);
                out.u16(underline.end);
                out.u8(underline.style as u8);
                out.zero(3);
            }
        }
        Msg::ImeCommit(v) => {
            let (start, end) = replacement_wire(v.replacement);
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.i32(start);
            out.i32(end);
            out.i32(v.relative_cursor);
            out.u16(v.text.len() as u16);
            out.u16(0);
            out.utf16_padded(&v.text);
        }
        Msg::ImeFinish(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u8(u8::from(v.keep_selection));
            out.zero(7);
        }
        Msg::ImeCancel(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
        }
        Msg::Drag(v) => {
            out.u64(v.target);
            out.u64(v.input_seq);
            out.u64(v.document_generation);
            out.u64(v.timestamp_ns);
            out.i32(v.x_256);
            out.i32(v.y_256);
            out.u32(v.modifiers);
            out.u32(v.drag_id);
            out.u8(v.kind as u8);
            out.u8(v.allowed_ops);
            out.zero(6);
        }
    }
    let body = (out.len - HEADER_LEN) as u16;
    out.buf[6..8].copy_from_slice(&body.to_le_bytes());
    debug_assert_eq!(out.len % 8, 0);
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// Decode

fn bool_byte(value: u8) -> Result<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => err("bad_bool"),
    }
}

/// Decodes and validates one message. `bytes` must be exactly one message (Mach inline
/// data or one SOCK_SEQPACKET datagram).
pub fn decode(bytes: &[u8]) -> Result<Envelope> {
    if bytes.len() < HEADER_LEN {
        return err("short_message");
    }
    if bytes.len() > MAX_MESSAGE {
        return err("message_too_large");
    }
    let mut header = Reader { bytes: &bytes[..HEADER_LEN], at: 0 };
    if header.u32()? != MAGIC {
        return err("bad_magic");
    }
    let kind = Kind::from_u16(header.u16()?).ok_or(WireError("unknown_kind"))?;
    let body_len = header.u16()? as usize;
    let seq = header.u64()?;
    if seq == 0 {
        return err("bad_seq");
    }
    if body_len != bytes.len() - HEADER_LEN {
        return err("body_length_mismatch");
    }
    if let Some(fixed) = kind.fixed_body_len() {
        if body_len != fixed {
            return err("bad_body_length");
        }
    }
    let mut r = Reader { bytes: &bytes[HEADER_LEN..], at: 0 };
    let msg = match kind {
        Kind::Connect => {
            let token: [u8; TOKEN_LEN] = r.take(TOKEN_LEN)?.try_into().unwrap();
            Msg::Connect(Connect {
                token,
                host_pid: r.u32()?,
                version_major: r.u16()?,
                version_minor: r.u16()?,
                capabilities: r.u64()?,
            })
        }
        Kind::Heartbeat => Msg::Heartbeat(Heartbeat { sequence: r.u64()?, host_time_ns: r.u64()? }),
        Kind::BufferAdd => {
            let target = r.u64()?;
            let total_bytes = r.u64()?;
            let modifier = r.u64()?;
            let buffer_id = r.u32()?;
            let width = r.u32()?;
            let height = r.u32()?;
            let fourcc = r.u32()?;
            let role = Role::decode(r.u8()?, "bad_role")?;
            let storage = Storage::decode(r.u8()?, "bad_storage")?;
            let plane_count = r.u8()?;
            r.reserved(1)?;
            let color = ColorSpace::decode(r.u16()?)?;
            let alpha = AlphaMode::decode(r.u16()?)?;
            let mut planes = [Plane::default(); MAX_PLANES];
            for plane in &mut planes {
                *plane = Plane { offset: r.u32()?, stride: r.u32()? };
            }
            Msg::BufferAdd(BufferAdd {
                target,
                total_bytes,
                modifier,
                buffer_id,
                width,
                height,
                fourcc,
                role,
                storage,
                plane_count,
                color,
                alpha,
                planes,
            })
        }
        Kind::BufferRemove => {
            let target = r.u64()?;
            let buffer_id = r.u32()?;
            r.reserved(4)?;
            Msg::BufferRemove(BufferRemove { target, buffer_id })
        }
        Kind::Frame => {
            if body_len < 112 || !(body_len - 112).is_multiple_of(16) {
                return err("bad_body_length");
            }
            let target = r.u64()?;
            let frame_id = r.u64()?;
            let document_generation = r.u64()?;
            let navigation_generation = r.u64()?;
            let begin_frame_seq = r.u64()?;
            let input_seq = r.u64()?;
            let paint_time_ns = r.u64()?;
            let send_time_ns = r.u64()?;
            let identity = r.u32()?;
            let buffer_id = r.u32()?;
            let config_seq = r.u32()?;
            let role = Role::decode(r.u8()?, "bad_role")?;
            let flags = r.u8()?;
            let damage_count = r.u16()? as usize;
            if damage_count > MAX_DAMAGE || body_len != 112 + 16 * damage_count {
                return err("bad_damage_count");
            }
            let content_width = r.u32()?;
            let content_height = r.u32()?;
            let logical_width = r.u32()?;
            let logical_height = r.u32()?;
            let scale_120 = r.u32()?;
            r.reserved(4)?;
            let popup_x = r.i32()?;
            let popup_y = r.i32()?;
            let mut damage = Vec::with_capacity(damage_count);
            for _ in 0..damage_count {
                damage.push(r.rect()?);
            }
            Msg::Frame(Frame {
                target,
                frame_id,
                document_generation,
                navigation_generation,
                begin_frame_seq,
                input_seq,
                paint_time_ns,
                send_time_ns,
                identity,
                buffer_id,
                config_seq,
                role,
                flags,
                content_width,
                content_height,
                logical_width,
                logical_height,
                scale_120,
                popup_x,
                popup_y,
                damage,
            })
        }
        Kind::SurfaceHide => {
            let target = r.u64()?;
            let role = Role::decode(r.u8()?, "bad_role")?;
            r.reserved(7)?;
            Msg::SurfaceHide(SurfaceHide { target, role })
        }
        Kind::Cursor => {
            let target = r.u64()?;
            let document_generation = r.u64()?;
            let buffer_id = r.u32()?;
            let kind = r.u16()?;
            let hotspot_x = r.u16()?;
            let hotspot_y = r.u16()?;
            let width = r.u16()?;
            let height = r.u16()?;
            r.reserved(2)?;
            let scale_120 = r.u32()?;
            r.reserved(4)?;
            Msg::Cursor(Cursor {
                target,
                document_generation,
                buffer_id,
                kind,
                hotspot_x,
                hotspot_y,
                width,
                height,
                scale_120,
            })
        }
        Kind::TextInput => {
            let target = r.u64()?;
            let document_generation = r.u64()?;
            let input_seq = r.u64()?;
            let caret = r.rect()?;
            let mode = TextMode::decode(r.u8()?, "bad_text_mode")?;
            let composing = bool_byte(r.u8()?)?;
            r.reserved(6)?;
            Msg::TextInput(TextInput { target, document_generation, input_seq, caret, mode, composing })
        }
        Kind::InputAck => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let verdict = Verdict::decode(r.u8()?, "bad_verdict")?;
            r.reserved(7)?;
            Msg::InputAck(InputAck { target, input_seq, verdict })
        }
        Kind::Connected => {
            let version_major = r.u16()?;
            let version_minor = r.u16()?;
            r.reserved(4)?;
            Msg::Connected(Connected { version_major, version_minor, capabilities: r.u64()? })
        }
        Kind::Release => {
            let target = r.u64()?;
            let frame_id = r.u64()?;
            let buffer_id = r.u32()?;
            let flags = r.u8()?;
            r.reserved(3)?;
            Msg::Release(Release { target, frame_id, buffer_id, flags })
        }
        Kind::BeginFrame => Msg::BeginFrame(BeginFrame {
            target: r.u64()?,
            sequence: r.u64()?,
            frame_time_ns: r.u64()?,
            interval_ns: r.u32()?,
            flags: r.u32()?,
        }),
        Kind::TargetConfig => {
            let target = r.u64()?;
            let config_seq = r.u32()?;
            let logical_width = r.u32()?;
            let logical_height = r.u32()?;
            let scale_120 = r.u32()?;
            let color = ColorSpace::decode(r.u16()?)?;
            let flags = r.u8()?;
            r.reserved(1)?;
            let frame_rate = r.u16()?;
            r.reserved(2)?;
            Msg::TargetConfig(TargetConfig {
                target,
                config_seq,
                logical_width,
                logical_height,
                scale_120,
                color,
                flags,
                frame_rate,
            })
        }
        Kind::Pointer => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let timestamp_ns = r.u64()?;
            let x_256 = r.i32()?;
            let y_256 = r.i32()?;
            let modifiers = r.u32()?;
            let buttons = r.u16()?;
            let pointer_id = r.u16()?;
            let pressure = r.u16()?;
            let kind = PointerKind::decode(r.u8()?, "bad_pointer_kind")?;
            let button = Button::decode(r.u8()?, "bad_button")?;
            let pointer_type = PointerType::decode(r.u8()?, "bad_pointer_type")?;
            let click_count = r.u8()?;
            r.reserved(2)?;
            Msg::Pointer(Pointer {
                target,
                input_seq,
                document_generation,
                timestamp_ns,
                x_256,
                y_256,
                modifiers,
                buttons,
                pointer_id,
                pressure,
                kind,
                button,
                pointer_type,
                click_count,
            })
        }
        Kind::Wheel => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let timestamp_ns = r.u64()?;
            let x_256 = r.i32()?;
            let y_256 = r.i32()?;
            let dx_256 = r.i32()?;
            let dy_256 = r.i32()?;
            let modifiers = r.u32()?;
            let delta_mode = DeltaMode::decode(r.u8()?, "bad_delta_mode")?;
            let phase = Phase::decode(r.u8()?, "bad_phase")?;
            let momentum_phase = Phase::decode(r.u8()?, "bad_phase")?;
            let precise = bool_byte(r.u8()?)?;
            Msg::Wheel(Wheel {
                target,
                input_seq,
                document_generation,
                timestamp_ns,
                x_256,
                y_256,
                dx_256,
                dy_256,
                modifiers,
                delta_mode,
                phase,
                momentum_phase,
                precise,
            })
        }
        Kind::Key => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let timestamp_ns = r.u64()?;
            let modifiers = r.u32()?;
            let code = r.u32()?;
            let native_code = r.u32()?;
            let kind = KeyKind::decode(r.u8()?, "bad_key_kind")?;
            let text_len = r.u8()? as usize;
            r.reserved(2)?;
            if text_len > MAX_KEY_TEXT {
                return err("text_too_long");
            }
            let text = r.utf16(text_len)?;
            r.reserved((MAX_KEY_TEXT - text_len) * 2)?;
            Msg::Key(Key {
                target,
                input_seq,
                document_generation,
                timestamp_ns,
                modifiers,
                code,
                native_code,
                kind,
                text,
            })
        }
        Kind::Gesture => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let timestamp_ns = r.u64()?;
            let x_256 = r.i32()?;
            let y_256 = r.i32()?;
            let modifiers = r.u32()?;
            let magnification_65536 = r.i32()?;
            let rotation_mdeg = r.i32()?;
            let kind = GestureKind::decode(r.u8()?, "bad_gesture_kind")?;
            let phase = GesturePhase::decode(r.u8()?, "bad_gesture_phase")?;
            r.reserved(2)?;
            Msg::Gesture(Gesture {
                target,
                input_seq,
                document_generation,
                timestamp_ns,
                x_256,
                y_256,
                modifiers,
                magnification_65536,
                rotation_mdeg,
                kind,
                phase,
            })
        }
        Kind::ImeSetComposition => {
            if body_len < 40 {
                return err("bad_body_length");
            }
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let start = r.i32()?;
            let end = r.i32()?;
            let text_len = r.u16()? as usize;
            let selection_start = r.u16()?;
            let selection_end = r.u16()?;
            let underline_count = r.u8()? as usize;
            r.reserved(1)?;
            if text_len > MAX_IME_TEXT || underline_count > MAX_UNDERLINES {
                return err("text_too_long");
            }
            if body_len != 40 + pad8(text_len * 2) + 8 * underline_count {
                return err("bad_body_length");
            }
            let text = r.utf16(text_len)?;
            r.reserved(pad8(text_len * 2) - text_len * 2)?;
            let mut underlines = Vec::with_capacity(underline_count);
            for _ in 0..underline_count {
                let start = r.u16()?;
                let end = r.u16()?;
                let style = UnderlineStyle::decode(r.u8()?, "bad_underline_style")?;
                r.reserved(3)?;
                underlines.push(Underline { start, end, style });
            }
            Msg::ImeSetComposition(ImeSetComposition {
                target,
                input_seq,
                document_generation,
                replacement: replacement(start, end)?,
                selection_start,
                selection_end,
                text,
                underlines,
            })
        }
        Kind::ImeCommit => {
            if body_len < 40 {
                return err("bad_body_length");
            }
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let start = r.i32()?;
            let end = r.i32()?;
            let relative_cursor = r.i32()?;
            let text_len = r.u16()? as usize;
            r.reserved(2)?;
            if text_len > MAX_IME_TEXT {
                return err("text_too_long");
            }
            if body_len != 40 + pad8(text_len * 2) {
                return err("bad_body_length");
            }
            let text = r.utf16(text_len)?;
            r.reserved(pad8(text_len * 2) - text_len * 2)?;
            Msg::ImeCommit(ImeCommit {
                target,
                input_seq,
                document_generation,
                replacement: replacement(start, end)?,
                relative_cursor,
                text,
            })
        }
        Kind::ImeFinish => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let keep_selection = bool_byte(r.u8()?)?;
            r.reserved(7)?;
            Msg::ImeFinish(ImeFinish { target, input_seq, document_generation, keep_selection })
        }
        Kind::ImeCancel => {
            Msg::ImeCancel(ImeCancel { target: r.u64()?, input_seq: r.u64()?, document_generation: r.u64()? })
        }
        Kind::Drag => {
            let target = r.u64()?;
            let input_seq = r.u64()?;
            let document_generation = r.u64()?;
            let timestamp_ns = r.u64()?;
            let x_256 = r.i32()?;
            let y_256 = r.i32()?;
            let modifiers = r.u32()?;
            let drag_id = r.u32()?;
            let kind = DragKind::decode(r.u8()?, "bad_drag_kind")?;
            let allowed_ops = r.u8()?;
            r.reserved(6)?;
            Msg::Drag(Drag {
                target,
                input_seq,
                document_generation,
                timestamp_ns,
                x_256,
                y_256,
                modifiers,
                drag_id,
                kind,
                allowed_ops,
            })
        }
    };
    r.end()?;
    validate(&msg)?;
    Ok(Envelope { seq, msg })
}

/// Decodes a message and requires it to travel in `direction`.
pub fn decode_from(bytes: &[u8], direction: Direction) -> Result<Envelope> {
    let envelope = decode(bytes)?;
    if envelope.msg.kind().direction() != direction {
        return err("wrong_direction");
    }
    Ok(envelope)
}
