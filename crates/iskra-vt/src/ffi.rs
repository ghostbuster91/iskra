//! Raw C ABI bindings for `libghostty-vt`.
//!
//! Layout and enum discriminants match `<ghostty/vt/*.h>` of `libghostty-vt` 1.1
//! (`libghostty-vt.so.1`), the release nixpkgs and other distributions package.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_int, c_void};

pub type GhosttyResult = c_int;
pub const GHOSTTY_SUCCESS: GhosttyResult = 0;
pub const GHOSTTY_OUT_OF_MEMORY: GhosttyResult = -1;
pub const GHOSTTY_INVALID_VALUE: GhosttyResult = -2;
pub const GHOSTTY_OUT_OF_SPACE: GhosttyResult = -3;
pub const GHOSTTY_NO_VALUE: GhosttyResult = -4;

pub enum GhosttyAllocator {}
pub enum GhosttyTerminalImpl {}
pub enum GhosttyRenderStateImpl {}
pub enum GhosttyRenderStateRowIteratorImpl {}
pub enum GhosttyRenderStateRowCellsImpl {}
pub enum GhosttyKeyEncoderImpl {}
pub enum GhosttyKeyEventImpl {}
pub enum GhosttyMouseEncoderImpl {}
pub enum GhosttyMouseEventImpl {}
pub enum GhosttyFormatterImpl {}
pub enum GhosttyTrackedGridRefImpl {}

pub type GhosttyTerminal = *mut GhosttyTerminalImpl;
pub type GhosttyRenderState = *mut GhosttyRenderStateImpl;
pub type GhosttyRenderStateRowIterator = *mut GhosttyRenderStateRowIteratorImpl;
pub type GhosttyRenderStateRowCells = *mut GhosttyRenderStateRowCellsImpl;
pub type GhosttyKeyEncoder = *mut GhosttyKeyEncoderImpl;
pub type GhosttyKeyEvent = *mut GhosttyKeyEventImpl;
pub type GhosttyMouseEncoder = *mut GhosttyMouseEncoderImpl;
pub type GhosttyMouseEvent = *mut GhosttyMouseEventImpl;
pub type GhosttyFormatter = *mut GhosttyFormatterImpl;
pub type GhosttyTrackedGridRef = *mut GhosttyTrackedGridRefImpl;

pub type GhosttyCell = u64;
pub type GhosttyRow = u64;
pub type GhosttyMode = u16;
pub type GhosttyMods = u16;
pub type GhosttyKittyKeyFlags = u8;

pub const fn ghostty_mode_new(value: u16, ansi: bool) -> GhosttyMode {
    (value & 0x7FFF) | ((ansi as u16) << 15)
}

pub const GHOSTTY_MODE_FOCUS_EVENT: GhosttyMode = ghostty_mode_new(1004, false);
pub const GHOSTTY_MODE_ALTERNATE_SCROLL: GhosttyMode = ghostty_mode_new(1007, false);
pub const GHOSTTY_MODE_BRACKETED_PASTE: GhosttyMode = ghostty_mode_new(2004, false);
pub const GHOSTTY_MODE_SYNC_OUTPUT: GhosttyMode = ghostty_mode_new(2026, false);
/// Tell the program when the terminal turns light or dark.
pub const GHOSTTY_MODE_COLOR_SCHEME_REPORT: GhosttyMode = ghostty_mode_new(2031, false);
pub const GHOSTTY_MODE_IN_BAND_RESIZE: GhosttyMode = ghostty_mode_new(2048, false);

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GhosttyString {
    pub ptr: *const u8,
    pub len: usize,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyBuffer {
    pub ptr: *mut u8,
    pub cap: usize,
    pub len: usize,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GhosttyColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union GhosttyStyleColorValue {
    pub palette: u8,
    pub rgb: GhosttyColorRgb,
}

/// Four bytes: the tag, then the palette index or the three colour bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyStyleColor {
    pub tag: u8,
    pub value: GhosttyStyleColorValue,
}

impl Default for GhosttyStyleColor {
    fn default() -> Self {
        Self {
            tag: GHOSTTY_STYLE_COLOR_NONE,
            value: GhosttyStyleColorValue {
                rgb: GhosttyColorRgb::default(),
            },
        }
    }
}

pub type GhosttyStyleFlags = u16;

pub const GHOSTTY_STYLE_FLAG_BOLD: GhosttyStyleFlags = 1 << 0;
pub const GHOSTTY_STYLE_FLAG_ITALIC: GhosttyStyleFlags = 1 << 1;
pub const GHOSTTY_STYLE_FLAG_FAINT: GhosttyStyleFlags = 1 << 2;
pub const GHOSTTY_STYLE_FLAG_BLINK: GhosttyStyleFlags = 1 << 3;
pub const GHOSTTY_STYLE_FLAG_INVERSE: GhosttyStyleFlags = 1 << 4;
pub const GHOSTTY_STYLE_FLAG_INVISIBLE: GhosttyStyleFlags = 1 << 5;
pub const GHOSTTY_STYLE_FLAG_STRIKETHROUGH: GhosttyStyleFlags = 1 << 6;
pub const GHOSTTY_STYLE_FLAG_OVERLINE: GhosttyStyleFlags = 1 << 7;
pub const GHOSTTY_STYLE_UNDERLINE_SHIFT: u32 = 8;
pub const GHOSTTY_STYLE_UNDERLINE_MASK: GhosttyStyleFlags = 0x7 << GHOSTTY_STYLE_UNDERLINE_SHIFT;

/// Sixteen bytes with a frozen layout: three colours, the flags, two reserved bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GhosttyStyle {
    pub fg_color: GhosttyStyleColor,
    pub bg_color: GhosttyStyleColor,
    pub underline_color: GhosttyStyleColor,
    pub flags: GhosttyStyleFlags,
    pub reserved: u16,
}

impl GhosttyStyle {
    pub const fn has(&self, flag: GhosttyStyleFlags) -> bool {
        self.flags & flag != 0
    }

    /// One of `GHOSTTY_SGR_UNDERLINE_*` (`GHOSTTY_STYLE_UNDERLINE` in `style.h`).
    pub const fn underline(&self) -> c_int {
        ((self.flags & GHOSTTY_STYLE_UNDERLINE_MASK) >> GHOSTTY_STYLE_UNDERLINE_SHIFT) as c_int
    }
}

pub const GHOSTTY_STYLE_COLOR_NONE: u8 = 0;
pub const GHOSTTY_STYLE_COLOR_PALETTE: u8 = 1;
pub const GHOSTTY_STYLE_COLOR_RGB: u8 = 2;

pub const GHOSTTY_SGR_UNDERLINE_NONE: c_int = 0;
pub const GHOSTTY_SGR_UNDERLINE_SINGLE: c_int = 1;
pub const GHOSTTY_SGR_UNDERLINE_DOUBLE: c_int = 2;
pub const GHOSTTY_SGR_UNDERLINE_CURLY: c_int = 3;
pub const GHOSTTY_SGR_UNDERLINE_DOTTED: c_int = 4;
pub const GHOSTTY_SGR_UNDERLINE_DASHED: c_int = 5;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyRenderStateColors {
    pub size: usize,
    pub background: GhosttyColorRgb,
    pub foreground: GhosttyColorRgb,
    pub cursor: GhosttyColorRgb,
    pub cursor_has_value: bool,
    pub palette: [GhosttyColorRgb; 256],
}

impl Default for GhosttyRenderStateColors {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            background: GhosttyColorRgb::default(),
            foreground: GhosttyColorRgb::default(),
            cursor: GhosttyColorRgb::default(),
            cursor_has_value: false,
            palette: [GhosttyColorRgb::default(); 256],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyTerminalModeConfig {
    pub mode: GhosttyMode,
    pub value: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union GhosttyTerminalScrollViewportValue {
    pub delta: isize,
    pub row: usize,
    pub _padding: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyTerminalScrollViewport {
    pub tag: c_int,
    pub value: GhosttyTerminalScrollViewportValue,
}

pub const GHOSTTY_TERMINAL_SCROLL_VIEWPORT_TOP: c_int = 0;
pub const GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM: c_int = 1;
pub const GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA: c_int = 2;
pub const GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW: c_int = 3;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GhosttySizeReportSize {
    pub rows: u16,
    pub columns: u16,
    pub cell_width: u32,
    pub cell_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyDeviceAttributesPrimary {
    pub conformance_level: u16,
    pub features: [u16; 64],
    pub num_features: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyDeviceAttributesSecondary {
    pub device_type: u16,
    pub firmware_version: u16,
    pub rom_cartridge: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyDeviceAttributesTertiary {
    pub unit_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyDeviceAttributes {
    pub primary: GhosttyDeviceAttributesPrimary,
    pub secondary: GhosttyDeviceAttributesSecondary,
    pub tertiary: GhosttyDeviceAttributesTertiary,
}

pub const GHOSTTY_DA_CONFORMANCE_VT220: u16 = 62;
pub const GHOSTTY_DA_FEATURE_ANSI_COLOR: u16 = 22;
pub const GHOSTTY_DA_FEATURE_CLIPBOARD: u16 = 52;
pub const GHOSTTY_DA_DEVICE_TYPE_VT220: u16 = 1;

pub const GHOSTTY_COLOR_SCHEME_LIGHT: c_int = 0;
pub const GHOSTTY_COLOR_SCHEME_DARK: c_int = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GhosttyTerminalScrollbar {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

pub const GHOSTTY_CLIPBOARD_LOCATION_STANDARD: c_int = 0;
pub const GHOSTTY_CLIPBOARD_LOCATION_SELECTION: c_int = 1;
pub const GHOSTTY_CLIPBOARD_LOCATION_PRIMARY: c_int = 2;

pub const GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS: c_int = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyClipboardContent {
    pub mime: GhosttyString,
    pub data: GhosttyString,
}

/// The answer to a clipboard write, a sized struct.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyClipboardWriteReply {
    pub size: usize,
    pub result: c_int,
    pub remember: bool,
}

pub type GhosttyClipboardWriteReplyFn =
    extern "C" fn(write: *const GhosttyClipboardWrite, reply: *const GhosttyClipboardWriteReply);

/// Frozen layout, 64 bytes. A write nobody answers through `reply` inside the callback is
/// denied.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyClipboardWrite {
    pub location: c_int,
    pub contents: *const GhosttyClipboardContent,
    pub contents_len: usize,
    pub name: GhosttyString,
    pub granted: bool,
    pub can_remember: bool,
    pub ctx: *const c_void,
    pub reply: Option<GhosttyClipboardWriteReplyFn>,
}

pub type GhosttyTerminalClipboardWriteFn = extern "C" fn(
    terminal: GhosttyTerminal,
    userdata: *mut c_void,
    write: *const GhosttyClipboardWrite,
);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyTerminalDesktopNotification {
    pub title: GhosttyString,
    pub body: GhosttyString,
}

pub const GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE: c_int = 0;
pub const GHOSTTY_TERMINAL_PROGRESS_STATE_SET: c_int = 1;
pub const GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR: c_int = 2;
pub const GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE: c_int = 3;
pub const GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE: c_int = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyTerminalProgressReport {
    pub state: c_int,
    pub progress: i8,
}

pub const GHOSTTY_POINT_TAG_ACTIVE: c_int = 0;
pub const GHOSTTY_POINT_TAG_VIEWPORT: c_int = 1;
pub const GHOSTTY_POINT_TAG_SCREEN: c_int = 2;
pub const GHOSTTY_POINT_TAG_HISTORY: c_int = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GhosttyPointCoordinate {
    pub x: u16,
    pub y: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union GhosttyPointValue {
    pub coordinate: GhosttyPointCoordinate,
    pub _padding: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyPoint {
    pub tag: c_int,
    pub value: GhosttyPointValue,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyGridRef {
    pub node: *mut c_void,
    pub x: u16,
    pub y: u16,
}

impl Default for GhosttyGridRef {
    fn default() -> Self {
        Self {
            node: std::ptr::null_mut(),
            x: 0,
            y: 0,
        }
    }
}

// Terminal options (GhosttyTerminalOption)
pub const GHOSTTY_TERMINAL_OPT_USERDATA: c_int = 1;
pub const GHOSTTY_TERMINAL_OPT_WRITE_PTY: c_int = 2;
pub const GHOSTTY_TERMINAL_OPT_BELL: c_int = 3;
pub const GHOSTTY_TERMINAL_OPT_XTVERSION: c_int = 5;
pub const GHOSTTY_TERMINAL_OPT_TITLE_CHANGED: c_int = 6;
pub const GHOSTTY_TERMINAL_OPT_SIZE: c_int = 7;
pub const GHOSTTY_TERMINAL_OPT_COLOR_SCHEME: c_int = 8;
pub const GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES: c_int = 9;
pub const GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND: c_int = 12;
pub const GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND: c_int = 13;
pub const GHOSTTY_TERMINAL_OPT_COLOR_CURSOR: c_int = 14;
pub const GHOSTTY_TERMINAL_OPT_COLOR_PALETTE: c_int = 15;
pub const GHOSTTY_TERMINAL_OPT_PWD_CHANGED: c_int = 26;
pub const GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE: c_int = 27;
pub const GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES: c_int = 28;
pub const GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES: c_int = 29;
pub const GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION: c_int = 30;
pub const GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT: c_int = 31;

// Terminal data (GhosttyTerminalData)
pub const GHOSTTY_TERMINAL_DATA_COLS: c_int = 1;
pub const GHOSTTY_TERMINAL_DATA_ROWS: c_int = 2;
pub const GHOSTTY_TERMINAL_DATA_CURSOR_X: c_int = 3;
pub const GHOSTTY_TERMINAL_DATA_CURSOR_Y: c_int = 4;
pub const GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN: c_int = 6;
pub const GHOSTTY_TERMINAL_SCREEN_PRIMARY: c_int = 0;
pub const GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS: c_int = 8;
pub const GHOSTTY_TERMINAL_DATA_SCROLLBAR: c_int = 9;
pub const GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING: c_int = 11;
pub const GHOSTTY_TERMINAL_DATA_TITLE: c_int = 12;
pub const GHOSTTY_TERMINAL_DATA_PWD: c_int = 13;
pub const GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE: c_int = 32;
pub const GHOSTTY_TERMINAL_DATA_MODE: c_int = 37;

// RenderState dirty values
pub const GHOSTTY_RENDER_STATE_DIRTY_FALSE: c_int = 0;
pub const GHOSTTY_RENDER_STATE_DIRTY_PARTIAL: c_int = 1;
pub const GHOSTTY_RENDER_STATE_DIRTY_FULL: c_int = 2;

// GhosttyCursorStyle (types.h), what `GHOSTTY_RENDER_STATE_DATA_CURSOR_VISUAL_STYLE` gives
pub const GHOSTTY_CURSOR_STYLE_BAR: c_int = 0;
pub const GHOSTTY_CURSOR_STYLE_BLOCK: c_int = 1;
pub const GHOSTTY_CURSOR_STYLE_UNDERLINE: c_int = 2;
pub const GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW: c_int = 3;

// RenderState data (GhosttyRenderStateData)
pub const GHOSTTY_RENDER_STATE_DATA_COLS: c_int = 1;
pub const GHOSTTY_RENDER_STATE_DATA_ROWS: c_int = 2;
pub const GHOSTTY_RENDER_STATE_DATA_DIRTY: c_int = 3;
pub const GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR: c_int = 4;
pub const GHOSTTY_RENDER_STATE_DATA_CURSOR_VISUAL_STYLE: c_int = 10;
pub const GHOSTTY_RENDER_STATE_DATA_CURSOR_VISIBLE: c_int = 11;
pub const GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_HAS_VALUE: c_int = 14;
pub const GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_X: c_int = 15;
pub const GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_Y: c_int = 16;
/// Every colour in one `GhosttyRenderStateColors`.
pub const GHOSTTY_RENDER_STATE_DATA_COLORS: c_int = 19;

// RenderState options
pub const GHOSTTY_RENDER_STATE_OPT_DIRTY: c_int = 1;

// RenderStateRow data & options
pub const GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY: c_int = 1;
pub const GHOSTTY_RENDER_STATE_ROW_DATA_RAW: c_int = 2;
pub const GHOSTTY_RENDER_STATE_ROW_DATA_CELLS: c_int = 3;
pub const GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY: c_int = 1;

// Row data & semantic prompt values (screen.h)
pub const GHOSTTY_ROW_DATA_WRAP: c_int = 1;
pub const GHOSTTY_ROW_DATA_WRAP_CONTINUATION: c_int = 2;
pub const GHOSTTY_ROW_DATA_GRAPHEME: c_int = 3;
pub const GHOSTTY_ROW_DATA_STYLED: c_int = 4;
pub const GHOSTTY_ROW_DATA_HYPERLINK: c_int = 5;
pub const GHOSTTY_ROW_DATA_SEMANTIC_PROMPT: c_int = 6;
pub const GHOSTTY_ROW_DATA_KITTY_VIRTUAL_PLACEHOLDER: c_int = 7;
pub const GHOSTTY_ROW_SEMANTIC_NONE: c_int = 0;
pub const GHOSTTY_ROW_SEMANTIC_PROMPT: c_int = 1;
pub const GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION: c_int = 2;

// RenderStateRowCells data
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW: c_int = 1;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE: c_int = 2;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN: c_int = 3;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR: c_int = 5;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR: c_int = 6;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_HAS_STYLING: c_int = 8;
pub const GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8: c_int = 9;

// Cell data, content tags & wide values (screen.h)
pub const GHOSTTY_CELL_DATA_CODEPOINT: c_int = 1;
pub const GHOSTTY_CELL_DATA_CONTENT_TAG: c_int = 2;
pub const GHOSTTY_CELL_DATA_WIDE: c_int = 3;
pub const GHOSTTY_CELL_DATA_HAS_STYLING: c_int = 5;
pub const GHOSTTY_CELL_DATA_STYLE_ID: c_int = 6;
pub const GHOSTTY_CELL_DATA_HAS_HYPERLINK: c_int = 7;
pub const GHOSTTY_CELL_DATA_SEMANTIC_CONTENT: c_int = 9;
pub const GHOSTTY_CELL_DATA_COLOR_PALETTE: c_int = 10;
pub const GHOSTTY_CELL_DATA_COLOR_RGB: c_int = 11;

pub const GHOSTTY_CELL_SEMANTIC_OUTPUT: c_int = 0;
pub const GHOSTTY_CELL_SEMANTIC_INPUT: c_int = 1;
pub const GHOSTTY_CELL_SEMANTIC_PROMPT: c_int = 2;

pub const GHOSTTY_CELL_CONTENT_CODEPOINT: c_int = 0;
pub const GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME: c_int = 1;
pub const GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE: c_int = 2;
pub const GHOSTTY_CELL_CONTENT_BG_COLOR_RGB: c_int = 3;

pub const GHOSTTY_CELL_WIDE_NARROW: c_int = 0;
pub const GHOSTTY_CELL_WIDE_WIDE: c_int = 1;
pub const GHOSTTY_CELL_WIDE_SPACER_TAIL: c_int = 2;
pub const GHOSTTY_CELL_WIDE_SPACER_HEAD: c_int = 3;

// Key encoder options
pub const GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT: c_int = 7;
pub const GHOSTTY_OPTION_AS_ALT_TRUE: c_int = 1;

// Key actions
pub const GHOSTTY_KEY_ACTION_RELEASE: c_int = 0;
pub const GHOSTTY_KEY_ACTION_PRESS: c_int = 1;
pub const GHOSTTY_KEY_ACTION_REPEAT: c_int = 2;

// Key mods
pub const GHOSTTY_MODS_SHIFT: GhosttyMods = 1 << 0;
pub const GHOSTTY_MODS_CTRL: GhosttyMods = 1 << 1;
pub const GHOSTTY_MODS_ALT: GhosttyMods = 1 << 2;
pub const GHOSTTY_MODS_SUPER: GhosttyMods = 1 << 3;
pub const GHOSTTY_MODS_CAPS_LOCK: GhosttyMods = 1 << 4;
pub const GHOSTTY_MODS_NUM_LOCK: GhosttyMods = 1 << 5;
pub const GHOSTTY_MODS_SHIFT_SIDE: GhosttyMods = 1 << 6;
pub const GHOSTTY_MODS_CTRL_SIDE: GhosttyMods = 1 << 7;
pub const GHOSTTY_MODS_ALT_SIDE: GhosttyMods = 1 << 8;
pub const GHOSTTY_MODS_SUPER_SIDE: GhosttyMods = 1 << 9;

// Focus events
pub const GHOSTTY_FOCUS_GAINED: c_int = 0;
pub const GHOSTTY_FOCUS_LOST: c_int = 1;

// Mouse event & encoder types
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GhosttyMousePosition {
    pub x: f32,
    pub y: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyMouseEncoderSize {
    pub size: usize,
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub padding_top: u32,
    pub padding_bottom: u32,
    pub padding_right: u32,
    pub padding_left: u32,
}

pub const GHOSTTY_MOUSE_ACTION_PRESS: c_int = 0;
pub const GHOSTTY_MOUSE_ACTION_RELEASE: c_int = 1;
pub const GHOSTTY_MOUSE_ACTION_MOTION: c_int = 2;

pub const GHOSTTY_MOUSE_BUTTON_UNKNOWN: c_int = 0;
pub const GHOSTTY_MOUSE_BUTTON_LEFT: c_int = 1;
pub const GHOSTTY_MOUSE_BUTTON_RIGHT: c_int = 2;
pub const GHOSTTY_MOUSE_BUTTON_MIDDLE: c_int = 3;
pub const GHOSTTY_MOUSE_BUTTON_FOUR: c_int = 4;
pub const GHOSTTY_MOUSE_BUTTON_FIVE: c_int = 5;
pub const GHOSTTY_MOUSE_BUTTON_SIX: c_int = 6;
pub const GHOSTTY_MOUSE_BUTTON_SEVEN: c_int = 7;

pub const GHOSTTY_MOUSE_ENCODER_OPT_EVENT: c_int = 1;
pub const GHOSTTY_MOUSE_ENCODER_OPT_FORMAT: c_int = 2;
pub const GHOSTTY_MOUSE_ENCODER_OPT_SIZE: c_int = 3;
pub const GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED: c_int = 4;

pub const GHOSTTY_FORMATTER_FORMAT_PLAIN: c_int = 0;

// GhosttyFormatterOption, with the type `ghostty_formatter_set` reads through `value`
/// `GhosttyFormatterFormat`.
pub const GHOSTTY_FORMATTER_OPT_EMIT: c_int = 1;
/// `bool`, false unless set.
pub const GHOSTTY_FORMATTER_OPT_UNWRAP: c_int = 2;
/// `bool`, true unless set.
pub const GHOSTTY_FORMATTER_OPT_TRIM: c_int = 3;
/// `GhosttySelection`; null formats the whole screen.
pub const GHOSTTY_FORMATTER_OPT_SELECTION: c_int = 4;
/// `GhosttyFormatterExtras`.
pub const GHOSTTY_FORMATTER_OPT_EXTRAS: c_int = 5;

pub type GhosttyFormatterExtras = u32;
pub const GHOSTTY_FORMATTER_EXTRAS_NONE: GhosttyFormatterExtras = 0;

/// Both ends belong to it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttySelection {
    pub start: GhosttyGridRef,
    pub end: GhosttyGridRef,
    pub rectangle: bool,
}

// Callback function types
pub type GhosttyTerminalWritePtyFn =
    extern "C" fn(terminal: GhosttyTerminal, userdata: *mut c_void, data: *const u8, len: usize);
pub type GhosttyTerminalTitleChangedFn =
    extern "C" fn(terminal: GhosttyTerminal, userdata: *mut c_void);
pub type GhosttyTerminalXtversionFn =
    extern "C" fn(terminal: GhosttyTerminal, userdata: *mut c_void) -> GhosttyString;
pub type GhosttyTerminalSizeFn = extern "C" fn(
    terminal: GhosttyTerminal,
    userdata: *mut c_void,
    out_size: *mut GhosttySizeReportSize,
) -> bool;
pub type GhosttyTerminalDeviceAttributesFn = extern "C" fn(
    terminal: GhosttyTerminal,
    userdata: *mut c_void,
    out_attrs: *mut GhosttyDeviceAttributes,
) -> bool;

unsafe extern "C" {
    pub fn ghostty_unicode_codepoint_width(cp: u32) -> u8;
    pub fn ghostty_terminal_new(
        allocator: *const GhosttyAllocator,
        terminal: *mut GhosttyTerminal,
        cols: u16,
        rows: u16,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_free(terminal: GhosttyTerminal);
    pub fn ghostty_terminal_resize(
        terminal: GhosttyTerminal,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_set(
        terminal: GhosttyTerminal,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_get(
        terminal: GhosttyTerminal,
        data: c_int,
        out: *mut c_void,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_vt_write(terminal: GhosttyTerminal, data: *const u8, len: usize);
    pub fn ghostty_terminal_scroll_viewport(
        terminal: GhosttyTerminal,
        behavior: GhosttyTerminalScrollViewport,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_grid_ref_track(
        terminal: GhosttyTerminal,
        point: GhosttyPoint,
        out_ref: *mut GhosttyTrackedGridRef,
    ) -> GhosttyResult;
    pub fn ghostty_tracked_grid_ref_free(tracked: GhosttyTrackedGridRef);
    pub fn ghostty_tracked_grid_ref_point(
        tracked: GhosttyTrackedGridRef,
        tag: c_int,
        out_point: *mut GhosttyPointCoordinate,
    ) -> GhosttyResult;
    pub fn ghostty_tracked_grid_ref_snapshot(
        tracked: GhosttyTrackedGridRef,
        out_ref: *mut GhosttyGridRef,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_grid_ref(
        terminal: GhosttyTerminal,
        point: GhosttyPoint,
        out_ref: *mut GhosttyGridRef,
    ) -> GhosttyResult;
    pub fn ghostty_grid_ref_cell(
        ref_: *const GhosttyGridRef,
        out_cell: *mut GhosttyCell,
    ) -> GhosttyResult;
    pub fn ghostty_grid_ref_row(
        ref_: *const GhosttyGridRef,
        out_row: *mut GhosttyRow,
    ) -> GhosttyResult;
    pub fn ghostty_grid_ref_graphemes(
        ref_: *const GhosttyGridRef,
        buf: *mut u32,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_grid_ref_hyperlink_uri(
        ref_: *const GhosttyGridRef,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_grid_ref_style(
        ref_: *const GhosttyGridRef,
        out_style: *mut GhosttyStyle,
    ) -> GhosttyResult;

    pub fn ghostty_formatter_terminal_new(
        allocator: *const GhosttyAllocator,
        formatter: *mut GhosttyFormatter,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_set(
        formatter: GhosttyFormatter,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_format_buf(
        formatter: GhosttyFormatter,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_free(formatter: GhosttyFormatter);

    pub fn ghostty_render_state_new(
        allocator: *const GhosttyAllocator,
        state: *mut GhosttyRenderState,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_free(state: GhosttyRenderState);
    pub fn ghostty_render_state_update(
        state: GhosttyRenderState,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_get(
        state: GhosttyRenderState,
        data: c_int,
        out: *mut c_void,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_set(
        state: GhosttyRenderState,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;

    pub fn ghostty_render_state_row_iterator_new(
        allocator: *const GhosttyAllocator,
        out_iterator: *mut GhosttyRenderStateRowIterator,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_row_iterator_free(iterator: GhosttyRenderStateRowIterator);
    pub fn ghostty_render_state_row_iterator_next(iterator: GhosttyRenderStateRowIterator) -> bool;
    pub fn ghostty_render_state_row_get(
        iterator: GhosttyRenderStateRowIterator,
        data: c_int,
        out: *mut c_void,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_row_set(
        iterator: GhosttyRenderStateRowIterator,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;

    pub fn ghostty_render_state_row_cells_new(
        allocator: *const GhosttyAllocator,
        out_cells: *mut GhosttyRenderStateRowCells,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_row_cells_free(cells: GhosttyRenderStateRowCells);
    pub fn ghostty_render_state_row_cells_next(cells: GhosttyRenderStateRowCells) -> bool;
    pub fn ghostty_render_state_row_cells_get(
        cells: GhosttyRenderStateRowCells,
        data: c_int,
        out: *mut c_void,
    ) -> GhosttyResult;

    pub fn ghostty_cell_get(cell: GhosttyCell, data: c_int, out: *mut c_void) -> GhosttyResult;
    pub fn ghostty_cell_get_multi(
        cell: GhosttyCell,
        count: usize,
        keys: *const c_int,
        values: *mut *mut c_void,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_row_get(row: GhosttyRow, data: c_int, out: *mut c_void) -> GhosttyResult;
    pub fn ghostty_row_get_multi(
        row: GhosttyRow,
        count: usize,
        keys: *const c_int,
        values: *mut *mut c_void,
        out_written: *mut usize,
    ) -> GhosttyResult;

    pub fn ghostty_color_palette_default(out: *mut GhosttyColorRgb);

    pub fn ghostty_key_encoder_new(
        allocator: *const GhosttyAllocator,
        encoder: *mut GhosttyKeyEncoder,
    ) -> GhosttyResult;
    pub fn ghostty_key_encoder_free(encoder: GhosttyKeyEncoder);
    pub fn ghostty_key_encoder_set_from_terminal(
        encoder: GhosttyKeyEncoder,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_key_encoder_set(
        encoder: GhosttyKeyEncoder,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_key_encoder_encode(
        encoder: GhosttyKeyEncoder,
        event: GhosttyKeyEvent,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;

    pub fn ghostty_key_event_new(
        allocator: *const GhosttyAllocator,
        event: *mut GhosttyKeyEvent,
    ) -> GhosttyResult;
    pub fn ghostty_key_event_free(event: GhosttyKeyEvent);
    pub fn ghostty_key_event_set_action(event: GhosttyKeyEvent, action: c_int) -> GhosttyResult;
    pub fn ghostty_key_event_set_key(event: GhosttyKeyEvent, key: c_int) -> GhosttyResult;
    pub fn ghostty_key_event_set_mods(event: GhosttyKeyEvent, mods: GhosttyMods) -> GhosttyResult;
    pub fn ghostty_key_event_set_consumed_mods(
        event: GhosttyKeyEvent,
        consumed_mods: GhosttyMods,
    ) -> GhosttyResult;
    pub fn ghostty_key_event_set_composing(
        event: GhosttyKeyEvent,
        composing: bool,
    ) -> GhosttyResult;
    /// The text is borrowed: it must stay alive until the event is encoded.
    pub fn ghostty_key_event_set_utf8(event: GhosttyKeyEvent, utf8: GhosttyString)
    -> GhosttyResult;
    pub fn ghostty_key_event_set_unshifted_codepoint(
        event: GhosttyKeyEvent,
        codepoint: u32,
    ) -> GhosttyResult;

    pub fn ghostty_focus_encode(
        event: c_int,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;

    pub fn ghostty_paste_encode(
        data: *mut u8,
        data_len: usize,
        bracketed: bool,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;

    pub fn ghostty_mouse_encoder_new(
        allocator: *const GhosttyAllocator,
        encoder: *mut GhosttyMouseEncoder,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_free(encoder: GhosttyMouseEncoder);
    pub fn ghostty_mouse_encoder_set(
        encoder: GhosttyMouseEncoder,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_set_from_terminal(
        encoder: GhosttyMouseEncoder,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_reset(encoder: GhosttyMouseEncoder) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_encode(
        encoder: GhosttyMouseEncoder,
        event: GhosttyMouseEvent,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;

    pub fn ghostty_mouse_event_new(
        allocator: *const GhosttyAllocator,
        event: *mut GhosttyMouseEvent,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_free(event: GhosttyMouseEvent);
    pub fn ghostty_mouse_event_set_action(event: GhosttyMouseEvent, action: c_int)
    -> GhosttyResult;
    pub fn ghostty_mouse_event_set_button(event: GhosttyMouseEvent, button: c_int)
    -> GhosttyResult;
    pub fn ghostty_mouse_event_clear_button(event: GhosttyMouseEvent) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_mods(
        event: GhosttyMouseEvent,
        mods: GhosttyMods,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_position(
        event: GhosttyMouseEvent,
        position: GhosttyMousePosition,
    ) -> GhosttyResult;
}

// ---------------------------------------------------------------------------
// Kitty graphics (<ghostty/vt/kitty_graphics.h>) and sys hooks (<ghostty/vt/sys.h>)
// ---------------------------------------------------------------------------

pub enum GhosttyKittyGraphicsImpl {}
pub enum GhosttyKittyGraphicsImageImpl {}
pub enum GhosttyKittyGraphicsPlacementIteratorImpl {}

pub type GhosttyKittyGraphics = *mut GhosttyKittyGraphicsImpl;
pub type GhosttyKittyGraphicsImage = *const GhosttyKittyGraphicsImageImpl;
pub type GhosttyKittyGraphicsPlacementIterator = *mut GhosttyKittyGraphicsPlacementIteratorImpl;

// Terminal options for Kitty graphics (GhosttyTerminalOption)
pub const GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT: c_int = 16;
pub const GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE: c_int = 17;
pub const GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE: c_int = 18;
pub const GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM: c_int = 19;
pub const GHOSTTY_TERMINAL_OPT_APC_MAX_BYTES_KITTY: c_int = 21;

// Terminal data for Kitty graphics (GhosttyTerminalData)
pub const GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_STORAGE_LIMIT: c_int = 26;
pub const GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS: c_int = 30;

// GhosttyKittyGraphicsData
pub const GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR: c_int = 1;
pub const GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION: c_int = 2;

// GhosttyKittyGraphicsPlacementData
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IMAGE_ID: c_int = 1;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_PLACEMENT_ID: c_int = 2;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IS_VIRTUAL: c_int = 3;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_X_OFFSET: c_int = 4;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Y_OFFSET: c_int = 5;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_COLUMNS: c_int = 10;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_ROWS: c_int = 11;
pub const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Z: c_int = 12;

// GhosttyKittyImageFormat
pub const GHOSTTY_KITTY_IMAGE_FORMAT_RGB: c_int = 0;
pub const GHOSTTY_KITTY_IMAGE_FORMAT_RGBA: c_int = 1;
pub const GHOSTTY_KITTY_IMAGE_FORMAT_PNG: c_int = 2;
pub const GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA: c_int = 3;
pub const GHOSTTY_KITTY_IMAGE_FORMAT_GRAY: c_int = 4;

// GhosttyKittyGraphicsImageData
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_ID: c_int = 1;
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH: c_int = 3;
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT: c_int = 4;
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT: c_int = 5;
/// The pixels as a `GhosttyString`, borrowed from the image. `GHOSTTY_NO_VALUE` until they
/// have arrived.
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS: c_int = 7;
pub const GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION: c_int = 9;

/// `GhosttyKittyGraphicsPlacementRenderInfo` (sized-struct ABI).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GhosttyKittyGraphicsPlacementRenderInfo {
    pub size: usize,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub viewport_visible: bool,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

impl Default for GhosttyKittyGraphicsPlacementRenderInfo {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            pixel_width: 0,
            pixel_height: 0,
            grid_cols: 0,
            grid_rows: 0,
            viewport_col: 0,
            viewport_row: 0,
            viewport_visible: false,
            source_x: 0,
            source_y: 0,
            source_width: 0,
            source_height: 0,
        }
    }
}

// GhosttySysOption
pub const GHOSTTY_SYS_OPT_USERDATA: c_int = 1;
pub const GHOSTTY_SYS_OPT_DECODE_PNG: c_int = 2;

/// `GhosttySysImage`: decoded RGBA output of the PNG decode callback.
#[repr(C)]
#[derive(Debug)]
pub struct GhosttySysImage {
    pub width: u32,
    pub height: u32,
    pub data: *mut u8,
    pub data_len: usize,
}

pub type GhosttySysDecodePngFn = extern "C" fn(
    userdata: *mut c_void,
    allocator: *const GhosttyAllocator,
    data: *const u8,
    data_len: usize,
    out: *mut GhosttySysImage,
) -> bool;

unsafe extern "C" {
    pub fn ghostty_sys_set(option: c_int, value: *const c_void) -> GhosttyResult;
    pub fn ghostty_alloc(allocator: *const GhosttyAllocator, len: usize) -> *mut u8;

    pub fn ghostty_kitty_graphics_get(
        graphics: GhosttyKittyGraphics,
        data: c_int,
        out: *mut c_void,
    ) -> GhosttyResult;
    pub fn ghostty_kitty_graphics_image(
        graphics: GhosttyKittyGraphics,
        image_id: u32,
    ) -> GhosttyKittyGraphicsImage;
    pub fn ghostty_kitty_graphics_image_get_multi(
        image: GhosttyKittyGraphicsImage,
        count: usize,
        keys: *const c_int,
        values: *mut *mut c_void,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_kitty_graphics_placement_iterator_new(
        allocator: *const GhosttyAllocator,
        out_iterator: *mut GhosttyKittyGraphicsPlacementIterator,
    ) -> GhosttyResult;
    pub fn ghostty_kitty_graphics_placement_iterator_free(
        iterator: GhosttyKittyGraphicsPlacementIterator,
    );
    pub fn ghostty_kitty_graphics_placement_iterator_set(
        iterator: GhosttyKittyGraphicsPlacementIterator,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_kitty_graphics_placement_next(
        iterator: GhosttyKittyGraphicsPlacementIterator,
    ) -> bool;
    pub fn ghostty_kitty_graphics_placement_get_multi(
        iterator: GhosttyKittyGraphicsPlacementIterator,
        count: usize,
        keys: *const c_int,
        values: *mut *mut c_void,
        out_written: *mut usize,
    ) -> GhosttyResult;
    pub fn ghostty_kitty_graphics_placement_render_info(
        iterator: GhosttyKittyGraphicsPlacementIterator,
        image: GhosttyKittyGraphicsImage,
        terminal: GhosttyTerminal,
        out_info: *mut GhosttyKittyGraphicsPlacementRenderInfo,
    ) -> GhosttyResult;
}

// The sizes the headers give for the structs whose layout is frozen. A field added, dropped or
// retyped here by mistake fails the build instead of corrupting what the library reads.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<GhosttyStyle>() == 16);
    assert!(size_of::<GhosttyGridRef>() == 16);
    assert!(size_of::<GhosttySelection>() == 40);
    assert!(size_of::<GhosttyClipboardWrite>() == 64);
    assert!(size_of::<GhosttyTerminalDesktopNotification>() == 32);
    assert!(size_of::<GhosttyTerminalProgressReport>() == 8);
};
