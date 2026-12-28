//! Ghostty-compatible custom shaders (ADR-0019).
//!
//! A custom shader is a Shadertoy-style GLSL `mainImage` that post-processes the focused pane.
//! It reads the pane as `iChannel0` and the cursor, focus and theme colours through Ghostty's
//! uniform names, so cursor shaders written for Ghostty run here.
//!
//! This module holds everything about it that needs no GPU: compiling the GLSL ([`compile`]),
//! the uniform block ([`Globals`]) and the state behind it ([`CustomShader`]), which also
//! decides when the window draws a frame only the shader asked for, and how often.

use std::error::Error;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use iskra_config::{ShaderAnimation, ShaderConfig};
use iskra_proto::{PaneId, WireRgb};
use wgpu::naga;

use crate::servers::ServerId;

const PREFIX: &str = include_str!("custom_shader_prefix.glsl");

/// `mainImage` sees the pane as its whole screen, and its alpha never reaches the window.
const SUFFIX: &str = "
void main() {
    vec4 iskraColor = vec4(0.0);
    mainImage(iskraColor, gl_FragCoord.xy - iskraOrigin);
    iskraFragColor = vec4(iskraColor.rgb, 1.0);
}
";

/// Errors reported for one shader, each on its own line.
const MAX_ERRORS: usize = 4;

/// Ghostty's `iCurrentCursorStyle` values.
pub const CURSOR_STYLE_BLOCK: i32 = 0;
pub const CURSOR_STYLE_BLOCK_HOLLOW: i32 = 1;
pub const CURSOR_STYLE_BAR: i32 = 2;
pub const CURSOR_STYLE_UNDERLINE: i32 = 3;

/// `iTimeCursorChange` / `iTimeFocus` before the first cursor move or focus: long ago.
const NEVER_SECS: f32 = -3600.0;

/// `iTime` is an `f32`, so the clock restarts while nothing is animating once it gets this far.
const CLOCK_REBASE: Duration = Duration::from_secs(3600);
const CLOCK_REBASE_TO: Duration = Duration::from_secs(60);

/// Compile a shader file's text into a validated fragment module with entry point `main`.
///
/// The error lists what is wrong, one problem per line, with line numbers in the user's file.
pub fn compile(source: &str) -> Result<naga::Module, String> {
    let full = format!("{PREFIX}{source}{SUFFIX}");
    let prefix_lines = PREFIX.lines().count() as u32;
    let user_lines = source.lines().count() as u32;
    let located = |line: Option<u32>, message: String| match line {
        Some(line) if line > prefix_lines && line <= prefix_lines + user_lines => {
            format!("line {}: {message}", line - prefix_lines)
        }
        _ => message,
    };

    let mut frontend = naga::front::glsl::Frontend::default();
    let options = naga::front::glsl::Options::from(naga::ShaderStage::Fragment);
    let module = frontend.parse(&options, &full).map_err(|errors| {
        let lines: Vec<String> = errors
            .errors
            .iter()
            .take(MAX_ERRORS)
            .map(|e| {
                let line = e
                    .meta
                    .is_defined()
                    .then(|| e.meta.location(&full).line_number);
                located(line, e.kind.to_string())
            })
            .collect();
        lines.join("\n")
    })?;

    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| {
        let line = e.location(&full).map(|l| l.line_number);
        located(line, error_chain(&e))
    })?;
    Ok(module)
}

/// An error and what caused it, as one line.
fn error_chain(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// The shader's uniform block, laid out as std140 lays out `Globals` in
/// `custom_shader_prefix.glsl`: a `vec3` is followed by a scalar or by padding, and array
/// elements are 16 bytes apart.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct Globals {
    /// The pane's size in pixels; `z` is 1.
    pub resolution: [f32; 3],
    /// Seconds on the shader's clock.
    pub time: f32,
    pub time_delta: f32,
    pub frame_rate: f32,
    pub frame: i32,
    pub sample_rate: f32,
    pub mouse: [f32; 4],
    pub date: [f32; 4],
    /// Left, bottom, width, height in pane pixels, y growing down (as Ghostty gives it).
    pub current_cursor: [f32; 4],
    pub previous_cursor: [f32; 4],
    pub current_cursor_color: [f32; 4],
    pub previous_cursor_color: [f32; 4],
    pub current_cursor_style: i32,
    pub previous_cursor_style: i32,
    pub cursor_visible: i32,
    pub focus: i32,
    pub time_cursor_change: f32,
    pub time_focus: f32,
    /// The pane's top-left corner in window pixels. The renderer fills it in.
    pub origin: [f32; 2],
    pub background: [f32; 4],
    pub foreground: [f32; 4],
    pub cursor_color: [f32; 4],
    pub cursor_text: [f32; 4],
    pub selection_foreground: [f32; 4],
    pub selection_background: [f32; 4],
    pub channel_time: [[f32; 4]; 4],
    pub channel_resolution: [[f32; 4]; 4],
    pub palette: [[f32; 4]; 256],
}

/// An sRGB colour as the shader gets it.
pub fn rgb(c: WireRgb) -> [f32; 3] {
    [
        f32::from(c.r) / 255.0,
        f32::from(c.g) / 255.0,
        f32::from(c.b) / 255.0,
    ]
}

fn padded(c: [f32; 3]) -> [f32; 4] {
    [c[0], c[1], c[2], 0.0]
}

/// The 256-colour palette: the theme's 16, the 6×6×6 cube and the grey ramp.
fn palette_256(ansi: &[WireRgb; 16]) -> [[f32; 4]; 256] {
    let mut palette = [[0.0; 4]; 256];
    for (slot, c) in palette.iter_mut().zip(ansi) {
        *slot = padded(rgb(*c));
    }
    let level = |i: usize| {
        if i == 0 {
            0.0
        } else {
            (55 + 40 * i) as f32 / 255.0
        }
    };
    for i in 0..216 {
        palette[16 + i] = [level(i / 36), level(i / 6 % 6), level(i % 6), 0.0];
    }
    for i in 0..24 {
        let v = (8 + 10 * i) as f32 / 255.0;
        palette[232 + i] = [v, v, v, 0.0];
    }
    palette
}

/// What the shader runs over and sees as its screen (`[shader] scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderTarget {
    /// One pane's area, padding included.
    Pane(PaneId),
    /// The whole window, chrome included.
    Window,
}

/// The cursor as the pane draws it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaderCursor {
    /// Left, top, width, height in pixels from the target's top-left corner.
    pub rect: [f32; 4],
    /// The colour the cursor has on screen.
    pub color: [f32; 3],
    /// The colour of the glyph drawn over a block cursor.
    pub text: [f32; 3],
    /// One of the `CURSOR_STYLE_*` values.
    pub style: i32,
}

/// What one frame looks like to the shader.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaderScene {
    pub target: ShaderTarget,
    /// The focused pane, whose cursor this is, and its server: each numbers its panes from 1.
    pub pane: (ServerId, PaneId),
    /// The target's size in pixels.
    pub size: (f32, f32),
    /// `None` while the pane shows no cursor.
    pub cursor: Option<ShaderCursor>,
    /// The pane has keyboard focus.
    pub focused: bool,
    /// The window has keyboard focus.
    pub window_focused: bool,
    pub background: [f32; 3],
    pub foreground: [f32; 3],
    pub theme_cursor: [f32; 3],
    pub selection_foreground: [f32; 3],
    pub selection_background: [f32; 3],
    /// The theme's 16 ANSI colours, the base of `iPalette`.
    pub ansi: [WireRgb; 16],
}

/// A loaded custom shader: its compiled module until a renderer takes it, and the uniforms it
/// is drawn with.
pub struct CustomShader {
    module: Option<naga::Module>,
    mode: ShaderAnimation,
    /// How long frames keep coming after the cursor moves or the pane gains focus.
    animation: Duration,
    /// The least time between two frames drawn for the animation alone (`max_fps`).
    frame_interval: Option<Duration>,
    epoch: Instant,
    last_frame: Option<Instant>,
    pane: Option<(ServerId, PaneId)>,
    /// Whether `current_cursor` has been initialized for the current pane/run.
    cursor_seeded: bool,
    focused: bool,
    window_focused: bool,
    cursor_changed_at: Option<Instant>,
    focused_at: Option<Instant>,
    animating: bool,
    ansi: [WireRgb; 16],
    globals: Box<Globals>,
}

impl CustomShader {
    pub fn new(module: naga::Module, config: &ShaderConfig, now: Instant) -> Self {
        let mut globals: Box<Globals> = Box::new(Globals::zeroed());
        globals.sample_rate = 44_100.0;
        globals.frame_rate = 60.0;
        globals.time_cursor_change = NEVER_SECS;
        globals.time_focus = NEVER_SECS;
        let ansi = [WireRgb { r: 0, g: 0, b: 0 }; 16];
        globals.palette = palette_256(&ansi);
        Self {
            module: Some(module),
            mode: config.animation,
            animation: Duration::from_secs_f32(config.animation_secs),
            frame_interval: Some(config.frame_rate_cap())
                .filter(|fps| *fps > 0)
                .map(|fps| Duration::from_secs(1) / fps),
            epoch: now,
            last_frame: None,
            pane: None,
            cursor_seeded: false,
            focused: false,
            window_focused: false,
            cursor_changed_at: None,
            focused_at: None,
            animating: false,
            ansi,
            globals,
        }
    }

    /// The compiled module, once: whoever builds the GPU pipeline takes it.
    pub fn take_module(&mut self) -> Option<naga::Module> {
        self.module.take()
    }

    /// Nothing to run over this frame: nothing is animating.
    pub fn idle(&mut self) {
        self.animating = false;
    }

    /// The uniforms of the last [`Self::frame`] or [`Self::tick`].
    pub fn globals(&self) -> &Globals {
        &self.globals
    }

    /// Whether the last frame fell inside an animation, so another one should follow it.
    pub fn animating(&self) -> bool {
        self.animating
    }

    /// When the next frame of the animation may be drawn under `max_fps`: `None` means now.
    /// A frame that is nearly due counts as due, so a display running at the cap's own rate
    /// is not made to skip every other refresh by a millisecond of jitter.
    pub fn next_frame_due(&self, now: Instant) -> Option<Instant> {
        let interval = self.frame_interval?;
        let due = self.last_frame? + interval;
        (now + interval / 10 < due).then_some(due)
    }

    fn secs(&self, at: Option<Instant>) -> f32 {
        match at {
            Some(at) if at >= self.epoch => at.duration_since(self.epoch).as_secs_f32(),
            Some(at) => -self.epoch.duration_since(at).as_secs_f32(),
            None => NEVER_SECS,
        }
    }

    /// Advance to the frame drawn at `now`, of a scene that may have changed, and return its
    /// uniforms.
    pub fn frame(&mut self, now: Instant, scene: &ShaderScene) -> &Globals {
        // Not while animating, where a jump in `iTime` would show. A shader that always
        // animates therefore loses time precision after hours, as it does in Ghostty.
        if !self.animating && now.duration_since(self.epoch) > CLOCK_REBASE {
            self.epoch = now - CLOCK_REBASE_TO;
        }

        // Measured from a pane's corner, another pane's cursor is not where this one came
        // from, so there is nothing to glide over: the shader starts afresh on the new pane.
        // Across the window the cursor really does travel from one pane to the other.
        let first = self.pane.is_none();
        let moved_pane = self.pane != Some(scene.pane);
        let restart = first || (moved_pane && matches!(scene.target, ShaderTarget::Pane(_)));
        self.pane = Some(scene.pane);
        if restart {
            self.cursor_seeded = false;
            self.cursor_changed_at = None;
        }
        if scene.focused && (restart || !self.focused) {
            self.focused_at = Some(now);
        }
        self.focused = scene.focused;
        self.window_focused = scene.window_focused;

        if scene.ansi != self.ansi {
            self.ansi = scene.ansi;
            self.globals.palette = palette_256(&self.ansi);
        }

        let g = &mut *self.globals;
        if let Some(cursor) = scene.cursor {
            let [x, y, w, h] = cursor.rect;
            let rect = [x, y + h, w, h];
            let color = [cursor.color[0], cursor.color[1], cursor.color[2], 1.0];
            if !self.cursor_seeded {
                g.previous_cursor = rect;
                g.previous_cursor_color = color;
                g.previous_cursor_style = cursor.style;
                self.cursor_seeded = true;
            } else if rect != g.current_cursor || color != g.current_cursor_color {
                g.previous_cursor = g.current_cursor;
                g.previous_cursor_color = g.current_cursor_color;
                g.previous_cursor_style = g.current_cursor_style;
                self.cursor_changed_at = Some(now);
            }
            g.current_cursor = rect;
            g.current_cursor_color = color;
            g.current_cursor_style = cursor.style;
            g.cursor_text = padded(cursor.text);
        }
        g.cursor_visible = i32::from(scene.cursor.is_some());
        g.focus = i32::from(scene.focused);

        g.resolution = [scene.size.0, scene.size.1, 1.0];
        g.channel_resolution[0] = [scene.size.0, scene.size.1, 1.0, 0.0];
        g.background = padded(scene.background);
        g.foreground = padded(scene.foreground);
        g.cursor_color = padded(scene.theme_cursor);
        g.selection_foreground = padded(scene.selection_foreground);
        g.selection_background = padded(scene.selection_background);

        self.advance(now);
        &self.globals
    }

    /// Advance to a frame drawn at `now` of the same scene as the last one: only the clock
    /// moves.
    pub fn tick(&mut self, now: Instant) -> &Globals {
        self.advance(now);
        &self.globals
    }

    fn advance(&mut self, now: Instant) {
        let delta = self
            .last_frame
            .map_or(0.0, |last| now.duration_since(last).as_secs_f32());
        self.last_frame = Some(now);
        let time = now.duration_since(self.epoch).as_secs_f32();
        let time_cursor_change = self.secs(self.cursor_changed_at);
        let time_focus = self.secs(self.focused_at);
        let g = &mut *self.globals;
        g.time = time;
        g.channel_time[0][0] = time;
        g.time_delta = delta;
        if delta > 0.0 {
            g.frame_rate = 1.0 / delta;
        }
        g.frame = g.frame.wrapping_add(1);
        g.time_cursor_change = time_cursor_change;
        g.time_focus = time_focus;

        // The frame of the change itself is within it even when it is zero.
        let within =
            |at: Option<Instant>| at.is_some_and(|at| now.duration_since(at) <= self.animation);
        self.animating = match self.mode {
            ShaderAnimation::Always => true,
            ShaderAnimation::Focused if self.window_focused => true,
            ShaderAnimation::Focused | ShaderAnimation::Cursor => {
                within(self.cursor_changed_at) || within(self.focused_at)
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

    const PASSTHROUGH: &str = "void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    fragColor = texture(iChannel0, fragCoord / iResolution.xy);
}
";

    fn scene(pane: u64, cursor_x: f32) -> ShaderScene {
        ShaderScene {
            target: ShaderTarget::Pane(PaneId(pane)),
            pane: (ServerId::HOME, PaneId(pane)),
            size: (800.0, 600.0),
            cursor: Some(ShaderCursor {
                rect: [cursor_x, 40.0, 10.0, 20.0],
                color: [1.0, 0.5, 0.0],
                text: [0.0; 3],
                style: CURSOR_STYLE_BLOCK,
            }),
            focused: true,
            window_focused: true,
            background: [0.0; 3],
            foreground: [1.0; 3],
            theme_cursor: [1.0, 0.5, 0.0],
            selection_foreground: [1.0; 3],
            selection_background: [0.2; 3],
            ansi: [WireRgb { r: 0, g: 0, b: 0 }; 16],
        }
    }

    fn shader_with(config: &ShaderConfig, now: Instant) -> CustomShader {
        CustomShader::new(compile(PASSTHROUGH).expect("compiles"), config, now)
    }

    /// Animating for `animation_ms` after a cursor move, at the display's rate.
    fn shader(animation_ms: u64, now: Instant) -> CustomShader {
        shader_with(
            &ShaderConfig {
                animation_secs: animation_ms as f32 / 1000.0,
                max_fps: Some(0),
                ..ShaderConfig::default()
            },
            now,
        )
    }

    #[test]
    fn a_ghostty_style_shader_compiles() {
        let module = compile(PASSTHROUGH).expect("compiles");
        assert_eq!(module.entry_points.len(), 1);
        assert_eq!(module.entry_points[0].name, "main");
        assert_eq!(module.entry_points[0].stage, naga::ShaderStage::Fragment);
    }

    #[test]
    fn the_shipped_lantern_cursor_shader_compiles() {
        compile(include_str!("../../../contrib/shaders/lantern-cursor.glsl"))
            .expect("contrib/shaders/lantern-cursor.glsl compiles");
    }

    #[test]
    fn a_compile_error_names_the_line_in_the_users_file() {
        let broken = "void mainImage(out vec4 fragColor, in vec2 fragCoord) {\n    fragColor = vec4(nope, 1.0);\n}\n";
        let err = compile(broken).expect_err("`nope` is undefined");
        assert!(err.starts_with("line 2: "), "{err}");
        assert!(err.contains("nope"), "{err}");

        let err = compile("float f() { return 1.0; }\n").expect_err("no mainImage");
        assert!(err.contains("mainImage"), "{err}");
        assert!(!err.starts_with("line "), "not a line of the user's: {err}");
    }

    /// The Rust struct and the GLSL block are two descriptions of the same bytes.
    #[test]
    fn globals_match_the_glsl_uniform_block() {
        let module = compile(PASSTHROUGH).expect("compiles");
        let (members, span) = module
            .types
            .iter()
            .find_map(|(_, ty)| match &ty.inner {
                naga::TypeInner::Struct { members, span }
                    if members
                        .iter()
                        .any(|m| m.name.as_deref() == Some("iResolution")) =>
                {
                    Some((members, *span))
                }
                _ => None,
            })
            .expect("the Globals block");
        let glsl: Vec<(&str, usize)> = members
            .iter()
            .map(|m| (m.name.as_deref().unwrap_or(""), m.offset as usize))
            .collect();
        let rust = vec![
            ("iResolution", offset_of!(Globals, resolution)),
            ("iTime", offset_of!(Globals, time)),
            ("iTimeDelta", offset_of!(Globals, time_delta)),
            ("iFrameRate", offset_of!(Globals, frame_rate)),
            ("iFrame", offset_of!(Globals, frame)),
            ("iSampleRate", offset_of!(Globals, sample_rate)),
            ("iMouse", offset_of!(Globals, mouse)),
            ("iDate", offset_of!(Globals, date)),
            ("iCurrentCursor", offset_of!(Globals, current_cursor)),
            ("iPreviousCursor", offset_of!(Globals, previous_cursor)),
            (
                "iCurrentCursorColor",
                offset_of!(Globals, current_cursor_color),
            ),
            (
                "iPreviousCursorColor",
                offset_of!(Globals, previous_cursor_color),
            ),
            (
                "iCurrentCursorStyle",
                offset_of!(Globals, current_cursor_style),
            ),
            (
                "iPreviousCursorStyle",
                offset_of!(Globals, previous_cursor_style),
            ),
            ("iCursorVisible", offset_of!(Globals, cursor_visible)),
            ("iFocus", offset_of!(Globals, focus)),
            ("iTimeCursorChange", offset_of!(Globals, time_cursor_change)),
            ("iTimeFocus", offset_of!(Globals, time_focus)),
            ("iskraOrigin", offset_of!(Globals, origin)),
            ("iBackgroundColor", offset_of!(Globals, background)),
            ("iForegroundColor", offset_of!(Globals, foreground)),
            ("iCursorColor", offset_of!(Globals, cursor_color)),
            ("iCursorText", offset_of!(Globals, cursor_text)),
            (
                "iSelectionForegroundColor",
                offset_of!(Globals, selection_foreground),
            ),
            (
                "iSelectionBackgroundColor",
                offset_of!(Globals, selection_background),
            ),
            ("iChannelTime", offset_of!(Globals, channel_time)),
            (
                "iChannelResolution",
                offset_of!(Globals, channel_resolution),
            ),
            ("iPalette", offset_of!(Globals, palette)),
        ];
        assert_eq!(glsl, rust);
        assert_eq!(span as usize, size_of::<Globals>());
    }

    #[test]
    fn a_cursor_move_becomes_previous_and_current_and_animates_for_the_window() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        s.frame(t0, &scene(1, 100.0));
        // Past the focus flash of the first frame.
        let t1 = t0 + Duration::from_secs(2);
        s.frame(t1, &scene(1, 100.0));
        assert!(!s.animating(), "nothing moved");

        let t2 = t1 + Duration::from_millis(100);
        let g = *s.frame(t2, &scene(1, 130.0));
        assert_eq!(g.previous_cursor, [100.0, 60.0, 10.0, 20.0]);
        assert_eq!(g.current_cursor, [130.0, 60.0, 10.0, 20.0]);
        assert_eq!(g.time_cursor_change, g.time);
        assert_eq!(g.cursor_visible, 1);
        assert!(s.animating());

        let g = *s.frame(t2 + Duration::from_millis(400), &scene(1, 130.0));
        assert_eq!(g.previous_cursor, [100.0, 60.0, 10.0, 20.0]);
        assert!((g.time - g.time_cursor_change - 0.4).abs() < 1e-3);
        assert!(s.animating());

        s.frame(t2 + Duration::from_millis(600), &scene(1, 130.0));
        assert!(!s.animating(), "the window has passed");
    }

    #[test]
    fn an_animation_of_no_time_still_gets_its_last_frame() {
        let t0 = Instant::now();
        let mut s = shader(0, t0);
        s.frame(t0, &scene(1, 100.0));
        let frame = Duration::from_millis(16);
        s.frame(t0 + frame, &scene(1, 130.0));
        assert!(s.animating(), "the first frame of the move is not the last");
        s.tick(t0 + 2 * frame);
        assert!(!s.animating());
    }

    #[test]
    fn gaining_focus_and_changing_pane_flash_but_do_not_glide() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        let g = *s.frame(t0, &scene(1, 100.0));
        assert_eq!(
            g.time_focus, g.time,
            "the first focused frame is a focus gain"
        );
        assert_eq!(g.time_cursor_change, NEVER_SECS);
        assert!(s.animating());

        // Another pane takes focus: its cursor did not travel from the first pane's.
        let t1 = t0 + Duration::from_secs(5);
        let g = *s.frame(t1, &scene(1, 200.0));
        assert_eq!(g.time_cursor_change, g.time);
        let g = *s.frame(t1, &scene(2, 300.0));
        assert_eq!(g.previous_cursor, g.current_cursor);
        assert_eq!(g.time_cursor_change, NEVER_SECS);
        assert_eq!(g.time_focus, g.time);

        // Nor from a pane of another host, which can have the same id.
        let t1 = t1 + Duration::from_secs(5);
        let mut elsewhere = scene(2, 500.0);
        elsewhere.pane.0 = ServerId(1);
        let g = *s.frame(t1, &elsewhere);
        assert_eq!(g.previous_cursor, g.current_cursor);
        assert_eq!(g.time_focus, g.time);
        s.frame(t1, &scene(2, 300.0));

        // The window loses and regains focus.
        let t2 = t1 + Duration::from_secs(5);
        let mut unfocused = scene(2, 300.0);
        unfocused.focused = false;
        let g = *s.frame(t2, &unfocused);
        assert_eq!(g.focus, 0);
        assert!(!s.animating());
        let g = *s.frame(t2 + Duration::from_secs(1), &scene(2, 300.0));
        assert_eq!((g.focus, g.time_focus), (1, g.time));
        assert!(s.animating());
    }

    #[test]
    fn across_the_window_the_cursor_glides_from_one_pane_to_the_next() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        let on_window = |pane: u64, x: f32| ShaderScene {
            target: ShaderTarget::Window,
            ..scene(pane, x)
        };
        let g = *s.frame(t0, &on_window(1, 100.0));
        assert_eq!(
            g.previous_cursor, g.current_cursor,
            "nowhere to come from yet"
        );

        let t1 = t0 + Duration::from_secs(5);
        let g = *s.frame(t1, &on_window(2, 700.0));
        assert_eq!(g.previous_cursor, [100.0, 60.0, 10.0, 20.0]);
        assert_eq!(g.current_cursor, [700.0, 60.0, 10.0, 20.0]);
        assert_eq!(g.time_cursor_change, g.time);
        assert!(
            g.time_focus < g.time,
            "no focus flash: the window kept its focus"
        );
    }

    #[test]
    fn animation_modes_decide_when_frames_keep_coming() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(30);
        let mode = |animation| ShaderConfig {
            animation,
            animation_secs: 0.5,
            ..ShaderConfig::default()
        };
        let mut unfocused = scene(1, 100.0);
        unfocused.focused = false;
        unfocused.window_focused = false;

        let mut cursor = shader_with(&mode(ShaderAnimation::Cursor), t0);
        cursor.frame(t0, &scene(1, 100.0));
        cursor.frame(later, &scene(1, 100.0));
        assert!(!cursor.animating(), "only after a move");

        let mut focused = shader_with(&mode(ShaderAnimation::Focused), t0);
        focused.frame(t0, &scene(1, 100.0));
        focused.frame(later, &scene(1, 100.0));
        assert!(focused.animating(), "all the time with focus");
        focused.frame(later + Duration::from_secs(1), &unfocused);
        assert!(!focused.animating(), "and not without");
        let mut moved = unfocused;
        moved.cursor = scene(1, 130.0).cursor;
        focused.frame(later + Duration::from_secs(2), &moved);
        assert!(focused.animating(), "but a cursor move still plays out");

        let mut always = shader_with(&mode(ShaderAnimation::Always), t0);
        always.frame(t0, &unfocused);
        always.frame(later, &unfocused);
        assert!(always.animating());
        always.idle();
        assert!(!always.animating(), "nothing to draw over");
    }

    #[test]
    fn a_tick_moves_only_the_clock() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        let before = *s.frame(t0, &scene(1, 100.0));
        let after = *s.tick(t0 + Duration::from_millis(100));
        assert_eq!(after.frame, before.frame + 1);
        assert!((after.time - before.time - 0.1).abs() < 1e-3);
        assert!((after.time_delta - 0.1).abs() < 1e-3);
        assert_eq!(after.current_cursor, before.current_cursor);
        assert_eq!(after.time_focus, before.time_focus);
        assert!(s.animating());
        s.tick(t0 + Duration::from_millis(600));
        assert!(!s.animating(), "the window ends on a tick as on a frame");
    }

    #[test]
    fn the_frame_rate_cap_says_when_the_next_animation_frame_is_due() {
        let t0 = Instant::now();
        let capped = ShaderConfig {
            max_fps: Some(50),
            ..ShaderConfig::default()
        };
        let mut s = shader_with(&capped, t0);
        assert_eq!(s.next_frame_due(t0), None, "nothing drawn yet");
        s.frame(t0, &scene(1, 100.0));
        // 20 ms apart. A 144 Hz display asks 7 ms after the frame: too early.
        let early = t0 + Duration::from_millis(7);
        assert_eq!(
            s.next_frame_due(early),
            Some(t0 + Duration::from_millis(20))
        );
        // A 50 Hz display asks about 20 ms after it, a little early or late: due.
        assert_eq!(s.next_frame_due(t0 + Duration::from_millis(19)), None);
        assert_eq!(s.next_frame_due(t0 + Duration::from_millis(21)), None);

        let mut uncapped = shader(500, t0);
        uncapped.frame(t0, &scene(1, 100.0));
        assert_eq!(
            uncapped.next_frame_due(early),
            None,
            "max_fps = 0 follows the display"
        );
    }

    #[test]
    fn a_hidden_cursor_keeps_its_last_place() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        s.frame(t0, &scene(1, 100.0));
        let mut hidden = scene(1, 100.0);
        hidden.cursor = None;
        let g = *s.frame(t0 + Duration::from_secs(2), &hidden);
        assert_eq!(g.cursor_visible, 0);
        assert_eq!(g.current_cursor, [100.0, 60.0, 10.0, 20.0]);
        assert!(!s.animating());

        // Starting with a hidden cursor (or switching panes while hidden) must not glide from
        // (0, 0) or the previous pane when the cursor first appears.
        let mut s2 = shader(500, t0);
        s2.frame(t0, &hidden);
        let g2 = *s2.frame(t0 + Duration::from_millis(16), &scene(1, 100.0));
        assert_eq!(g2.previous_cursor, g2.current_cursor);
        assert!(g2.time_cursor_change < 0.0);
    }

    #[test]
    fn the_clock_restarts_between_animations_without_losing_precision() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        s.frame(t0, &scene(1, 100.0));
        let late = t0 + Duration::from_secs(48 * 3600);
        s.frame(late, &scene(1, 100.0));
        let g = *s.frame(late + Duration::from_millis(16), &scene(1, 130.0));
        assert!(g.time < 120.0, "iTime restarted: {}", g.time);
        assert_eq!(g.time_cursor_change, g.time);
        assert!(g.time_focus < 0.0, "focus was gained before the restart");
    }

    #[test]
    fn the_palette_holds_the_theme_the_cube_and_the_grey_ramp() {
        let t0 = Instant::now();
        let mut s = shader(500, t0);
        let mut themed = scene(1, 100.0);
        themed.ansi[1] = WireRgb { r: 255, g: 0, b: 0 };
        let p = s.frame(t0, &themed).palette;
        assert_eq!(p[1], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(p[16], [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(p[231], [1.0, 1.0, 1.0, 0.0]);
        assert_eq!(p[232][0], 8.0 / 255.0);
        assert_eq!(p[255][0], 238.0 / 255.0);
    }
}
