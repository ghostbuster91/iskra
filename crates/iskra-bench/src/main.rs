//! Deterministic headless performance benchmark & regression-gate runner for `iskra`.
//!
//! Benchmarks the exact hot paths along the single-parse pipeline:
//! - `iskra-vt`: `vt_write`, full/sparse/OSC-8 `snapshot_dirty`, `hyperlink_at_viewport`
//! - `iskra-proto` + `iskra-server` + `iskra-gui`: style-span wire encode, zero-copy `postcard` frame encode/decode, `apply_dirty_rows`
//! - `iskra-gui::text::TextEngine`: precomputed row-hash hits, vertical scroll reuse, Telescope split-scroll (`ascii_cache`/`char_cache`/`run_cache`)
//! - `iskra-server`: single-character `key-to-frame` round-trip latency (modeled on `buntec/key-to-photon`:
//!   <https://github.com/buntec/key-to-photon>), end-to-end PTY bursts under `FrameAck` pacing, one viewer
//!   scrolling history while another types, and bursts with the only viewer parked in history
//!
//! Usage:
//!   iskra-bench [--iters N] [--filter SUBSTR] [--save PATH] [--check BASELINE.json] [--max-regression PCT]

use std::collections::BTreeMap;
use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use cosmic_text::FontSystem;
use iskra_gui::client::apply_wire_update;
use iskra_gui::text::TextEngine;
use iskra_proto::framing::{
    FrameReader, ReadStatus, encode_frame, read_frame_blocking, write_frame_blocking,
};
use iskra_proto::{
    ClientMsg, PaneId, ServerMsg, WireImageEncoding, WireKeyAction, WireKeyEvent, WireViewport,
};
use iskra_server::convert::dirty_frame_to_wire;
use iskra_server::kitty::{ClientImages, PaneKitty};
use iskra_server::rowcopy::RowShadow;
use iskra_server::testing::TestServer;
use iskra_vt::{Frame, Key, Terminal};
use serde_json::{Value, json};

const COLS: u16 = 220;
const ROWS: u16 = 68;
const CELL_W_PX: u32 = 10;
const CELL_H_PX: u32 = 20;

#[derive(Debug, Clone, PartialEq)]
struct BenchResult {
    name: String,
    iters: usize,
    mean_us: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    note: String,
}

#[derive(Debug, Clone)]
struct CliArgs {
    iters: usize,
    filter: Option<String>,
    save: Option<PathBuf>,
    check: Option<PathBuf>,
    max_regression_pct: f64,
    cols: u16,
    rows: u16,
    no_shape: bool,
    dump_screen: bool,
    exec_cmd: Option<Vec<String>>,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            iters: 120,
            filter: None,
            save: None,
            check: None,
            max_regression_pct: 15.0,
            cols: COLS,
            rows: ROWS,
            no_shape: false,
            dump_screen: false,
            exec_cmd: None,
        }
    }
}

fn parse_args() -> Result<CliArgs, String> {
    let mut cfg = CliArgs::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--iters" | "-n" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--iters requires a positive integer".to_string())?;
                cfg.iters = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --iters value: {val}"))?
                    .max(5);
            }
            "--filter" | "-f" => {
                cfg.filter = Some(
                    args.next()
                        .ok_or_else(|| "--filter requires a substring".to_string())?,
                );
            }
            "--save" => {
                cfg.save = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--save requires a file path".to_string())?,
                ));
            }
            "--check" => {
                cfg.check =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        "--check requires a baseline JSON path".to_string()
                    })?));
            }
            "--max-regression" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--max-regression requires a percentage".to_string())?;
                cfg.max_regression_pct = val
                    .parse::<f64>()
                    .map_err(|_| format!("invalid --max-regression value: {val}"))?;
            }
            "--cols" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--cols requires a positive integer".to_string())?;
                cfg.cols = val
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --cols value: {val}"))?
                    .max(1);
            }
            "--rows" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--rows requires a positive integer".to_string())?;
                cfg.rows = val
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --rows value: {val}"))?
                    .max(1);
            }
            "--no-shape" => {
                cfg.no_shape = true;
            }
            "--dump-screen" => {
                cfg.dump_screen = true;
            }
            "--exec" => {
                let mut cmd: Vec<String> = args.collect();
                if cmd.first().is_some_and(|s| s == "--") {
                    cmd.remove(0);
                }
                if cmd.is_empty() {
                    return Err("--exec requires a command to run".to_string());
                }
                cfg.exec_cmd = Some(cmd);
                break;
            }
            "--help" | "-h" => {
                println!(
                    "iskra-bench — headless pipeline benchmark & regression gate\n\n\
                     Options:\n\
                       --iters, -n <N>           Timed iterations per benchmark (default: 120)\n\
                       --filter, -f <SUBSTR>     Only run benchmarks whose name contains SUBSTR\n\
                       --save <FILE.json>        Write results as a JSON baseline\n\
                       --check <BASELINE.json>   Fail if any p50 regresses beyond --max-regression\n\
                       --max-regression <PCT>    Allowed p50 slowdown percentage (default: 15.0)\n\
                       --cols <N>                Viewport columns for --exec (default: {COLS})\n\
                       --rows <N>                Viewport rows for --exec (default: {ROWS})\n\
                       --no-shape                Skip TextEngine shaping in --exec mode\n\
                       --exec [--] <CMD...>      Run an external benchmark (e.g. vtebench, notcurses-demo)\n\
                                                 inside a headless iskra-server pane with FrameAck pacing"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn summarize(name: &str, mut samples_us: Vec<f64>, note: String) -> BenchResult {
    samples_us.sort_by(f64::total_cmp);
    let n = samples_us.len().max(1);
    let mean_us = samples_us.iter().sum::<f64>() / n as f64;
    let pct = |p: f64| -> f64 {
        let idx = (((n - 1) as f64) * p).round() as usize;
        samples_us[idx.min(n - 1)]
    };
    BenchResult {
        name: name.to_string(),
        iters: n,
        mean_us,
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        note,
    }
}

fn measure<F>(name: &str, warmup: usize, iters: usize, note: String, mut f: F) -> BenchResult
where
    F: FnMut(usize),
{
    for i in 0..warmup {
        f(i);
    }
    let mut samples = Vec::with_capacity(iters);
    for i in 0..iters {
        let t0 = Instant::now();
        f(warmup + i);
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    summarize(name, samples, note)
}

/// Build a realistic ~24 KB `220x68` Neovim Telescope picker frame with truecolor SGR,
/// box-drawing borders (`─`, `│`, `╭`, `╮`), left file list, and right syntax-highlighted
/// Rust/Nix preview containing programming ligatures (`->`, `::`, `//`, `==`, `!=`).
fn build_telescope_ansi(step: usize) -> Vec<u8> {
    let mut out = String::with_capacity(32 * 1024);
    out.push_str("\x1b[?2026h\x1b[H");

    // Top border row
    out.push_str("\x1b[38;2;126;156;216m\x1b[48;2;31;31;40m╭");
    for _ in 0..98 {
        out.push('─');
    }
    out.push_str("╮ ╭");
    for _ in 0..117 {
        out.push('─');
    }
    out.push_str("╮\x1b[K\r\n");

    let code_lines = [
        "use std::collections::{HashMap, HashSet}; // zero-copy cache",
        "fn shape_row(&mut self, cells: &[Cell]) -> Result<usize, io::Error> {",
        "    if left != right && cur >= limit || count == 0 {",
        "        self.row_cache.insert(hash, CachedRow { last_used: tick });",
        "    }",
        "    let ratio = (avail_w / cell_w).floor().max(1.0) as u16;",
        "    // sha256-0123456789abcdef0123456789abcdef0123456789abcdef=",
        "    self.client.send(&ClientMsg::FrameAck { seq })?;",
    ];

    for r in 1..(ROWS as usize - 4) {
        let file_idx = r + step;
        let selected = r == 10;
        if selected {
            out.push_str("\x1b[48;2;45;79;103m\x1b[38;2;230;195;132m│ › ");
        } else {
            out.push_str("\x1b[48;2;31;31;40m\x1b[38;2;220;215;186m│ • ");
        }
        let path = format!("crates/iskra-gui/src/module_{file_idx:04}.rs");
        out.push_str(&path);
        for _ in path.len()..95 {
            out.push(' ');
        }
        out.push_str("\x1b[48;2;31;31;40m\x1b[38;2;126;156;216m│ │ ");

        let src = code_lines[(r + step / 4) % code_lines.len()];
        out.push_str(&format!(
            "\x1b[38;2;114;113;105m{:>3} \x1b[38;2;152;187;108m{src}",
            r
        ));
        let used = 4 + src.len();
        for _ in used..116 {
            out.push(' ');
        }
        out.push_str("\x1b[38;2;126;156;216m│\x1b[K\r\n");
    }

    // Bottom border & prompt line
    out.push_str("\x1b[38;2;126;156;216m╰");
    for _ in 0..98 {
        out.push('─');
    }
    out.push_str("╯ ╰");
    for _ in 0..117 {
        out.push('─');
    }
    out.push_str("╯\x1b[K\r\n");
    out.push_str(&format!(
        "\x1b[38;2;230;195;132m  Find Files ({}/2400) > iskra\x1b[K\x1b[?2026l",
        step + 1
    ));
    out.into_bytes()
}

/// Build a 3-row sparse diff (typical Telescope highlight move without scrolling).
fn build_sparse_ansi(step: usize) -> Vec<u8> {
    let row = 5 + (step % 40);
    format!(
        "\x1b[?2026h\x1b[{};3H\x1b[48;2;31;31;40m\x1b[38;2;220;215;186m  file_{:04}.rs   \
         \x1b[{};3H\x1b[48;2;45;79;103m\x1b[38;2;230;195;132m> file_{:04}.rs   \
         \x1b[66;3H\x1b[48;2;31;31;40mCount: {:04}\x1b[?2026l",
        row,
        step,
        row + 1,
        step + 1,
        step + 1
    )
    .into_bytes()
}

/// Build a frame with 20 rows containing OSC 8 hyperlinks.
fn build_osc8_ansi(step: usize) -> Vec<u8> {
    let mut out = String::with_capacity(8 * 1024);
    out.push_str("\x1b[H");
    for r in 0..20 {
        out.push_str(&format!(
            "  [{r:02}] \x1b]8;;https://github.com/example/iskra/issues/{}\x07\
             \x1b[38;2;126;156;216missue #{}\x1b]8;;\x07  build log line {}\x1b[K\r\n",
            step + r,
            step + r,
            step + r
        ));
    }
    out.into_bytes()
}

fn bench_vt_write(iters: usize) -> BenchResult {
    let payloads: Vec<Vec<u8>> = (0..8).map(build_telescope_ansi).collect();
    let avg_kb =
        payloads.iter().map(Vec::len).sum::<usize>() as f64 / payloads.len() as f64 / 1024.0;
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    measure(
        "vt_write_telescope_full",
        10,
        iters,
        format!("{avg_kb:.1}KB ANSI"),
        |i| {
            term.vt_write(&payloads[i % payloads.len()]);
        },
    )
}

fn bench_vt_snapshot_full(iters: usize) -> BenchResult {
    let payloads: Vec<Vec<u8>> = (0..8).map(build_telescope_ansi).collect();
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let mut dirty_rows = 0usize;
    let mut samples = Vec::with_capacity(iters);
    for i in 0..(10 + iters) {
        term.vt_write(&payloads[i % payloads.len()]);
        let t0 = Instant::now();
        let snap = term.snapshot_dirty(false).expect("dirty frame");
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if i >= 10 {
            samples.push(elapsed);
            dirty_rows = snap.dirty_rows.len();
        }
        black_box(snap);
    }
    summarize(
        "vt_snapshot_dirty_full",
        samples,
        format!("{dirty_rows}/{ROWS} rows"),
    )
}

fn bench_vt_snapshot_sparse(iters: usize) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    term.vt_write(&build_telescope_ansi(0));
    let _ = term.snapshot_dirty(true);
    let mut dirty_rows = 0usize;
    let mut samples = Vec::with_capacity(iters);
    for i in 0..(10 + iters) {
        let bytes = build_sparse_ansi(i);
        term.vt_write(&bytes);
        let t0 = Instant::now();
        let snap = term.snapshot_dirty(false).expect("dirty frame");
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if i >= 10 {
            samples.push(elapsed);
            dirty_rows = snap.dirty_rows.len();
        }
        black_box(snap);
    }
    summarize(
        "vt_snapshot_dirty_sparse",
        samples,
        format!("{dirty_rows}/{ROWS} rows"),
    )
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Kitty `a=T` direct transmission split into protocol-sized (4 KiB) base64 chunks.
fn build_kitty_transmit(id: u32, width: u32, height: u32, rgba: &[u8], action: &str) -> Vec<u8> {
    let payload = base64_encode(rgba);
    let mut out = Vec::with_capacity(payload.len() + payload.len() / 4096 * 16 + 64);
    let mut chunks = payload.as_bytes().chunks(4096).peekable();
    let mut first = true;
    while let Some(c) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        let ctrl = if first {
            format!("a={action},f=32,s={width},v={height},i={id},q=2,C=1,m={more}")
        } else {
            format!("m={more}")
        };
        first = false;
        out.extend_from_slice(format!("\x1b_G{ctrl};").as_bytes());
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// Animation-style workload (notcurses `xray`/`view`): send a 256x256 RGBA image again under the
/// id of the one on screen, then run the server-side placement refresh + per-client chunk
/// delivery. Each frame places itself: libghostty-vt 1.1 drops the placements of the image it
/// replaces.
fn bench_kitty_retransmit(iters: usize) -> BenchResult {
    let (w, h) = (256u32, 256u32);
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let frames: Vec<Vec<u8>> = (0..2u8)
        .map(|k| {
            let rgba: Vec<u8> = (0..w * h * 4)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(k))
                .collect();
            build_kitty_transmit(1, w, h, &rgba, "T")
        })
        .collect();
    term.vt_write(&build_kitty_transmit(
        1,
        w,
        h,
        &vec![0; (w * h * 4) as usize],
        "T",
    ));
    let mut kitty = PaneKitty::default();
    let mut client = ClientImages::default();
    let mut msgs = Vec::new();
    kitty.refresh(&mut term, true, true);
    client.sync_pane(PaneId(1), &kitty, &term, &mut msgs);
    let mut bytes = 0usize;
    let result = measure("kitty_retransmit_256_frame", 5, iters, String::new(), |i| {
        term.vt_write(&frames[i % 2]);
        let placements = kitty.refresh(&mut term, false, false);
        msgs.clear();
        bytes = client
            .sync_pane(PaneId(1), &kitty, &term, &mut msgs)
            .pixel_bytes;
        black_box((placements, &msgs));
    });
    BenchResult {
        note: format!("{}KiB RGBA vt+refresh+chunk", bytes / 1024),
        ..result
    }
}

/// A 1024x1024 RGBA page (one 4 MiB chunk) that looks like a rendered document: white, with
/// dark runs of "words" on 24 px lines, as `leaf` or a PDF viewer sends.
fn document_page_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![255u8; (size * size * 4) as usize];
    for y in 0..size {
        if y % 24 >= 14 {
            continue;
        }
        let mut x = 40;
        // Words are fixed per text line, so the glyph rows of a line repeat.
        let mut line_seed = 0x2545_f491_u32 ^ (y / 24);
        while x + 80 < size - 40 {
            line_seed = line_seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let word = 20 + (line_seed >> 16) % 60;
            for dx in 0..word {
                if (dx + y) % 3 != 0 {
                    let i = ((y * size + x + dx) * 4) as usize;
                    rgba[i..i + 3].copy_from_slice(&[30, 30, 40]);
                }
            }
            x += word + 10;
        }
    }
    rgba
}

/// Remote delivery (ADR-0028): the cost of compressing one 4 MiB document page for a client that
/// asked for zstd, against sending it raw. The client forgets the image each time, so every
/// iteration builds its chunk messages again.
fn bench_kitty_page_delivery(iters: usize, encoding: WireImageEncoding) -> BenchResult {
    let size = 1024u32;
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    term.vt_write(&build_kitty_transmit(
        1,
        size,
        size,
        &document_page_rgba(size),
        "T",
    ));
    let mut kitty = PaneKitty::default();
    kitty.refresh(&mut term, true, true);
    let mut client = ClientImages::default();
    client.set_encoding(encoding);
    let mut msgs = Vec::new();
    let mut stats = client.sync_pane(PaneId(1), &kitty, &term, &mut msgs);
    let name = match encoding {
        WireImageEncoding::Raw => "kitty_page_delivery_raw",
        WireImageEncoding::Zstd => "kitty_page_delivery_zstd",
    };
    let result = measure(name, 3, iters, String::new(), |_| {
        client.clear();
        msgs.clear();
        stats = client.sync_pane(PaneId(1), &kitty, &term, &mut msgs);
        black_box(&msgs);
    });
    BenchResult {
        note: format!(
            "{}KiB page -> {}KiB on the wire",
            stats.pixel_bytes / 1024,
            stats.wire_bytes / 1024
        ),
        ..result
    }
}

/// Unicode placeholders (`U=1`): placement refresh with rows dirty on a pane with 5,000 rows of
/// history where 20 rows of 40 placeholder cells show one image, which scans the viewport for
/// placeholder runs.
fn bench_kitty_placeholder_refresh(iters: usize) -> BenchResult {
    const ROW_COL: [char; 4] = ['\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}'];
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    for line in 0..5000 {
        term.vt_write(format!("history line {line}\r\n").as_bytes());
    }
    term.vt_write(&build_kitty_transmit(
        1,
        64,
        64,
        &vec![128; 64 * 64 * 4],
        "t",
    ));
    term.vt_write(b"\x1b_Ga=p,i=1,U=1,c=40,r=20,q=2\x1b\\");
    let mut text = String::from("\x1b[38;5;1m");
    for row in 0..20 {
        // The first cell of a row names its image row; the rest continue it.
        text.push('\u{10EEEE}');
        text.push(ROW_COL[row % 4]);
        text.push(ROW_COL[0]);
        for _ in 1..40 {
            text.push('\u{10EEEE}');
        }
        text.push_str("\r\n");
    }
    term.vt_write(text.as_bytes());
    let mut kitty = PaneKitty::default();
    let placements = kitty.refresh(&mut term, true, true).map_or(0, |p| p.len());
    measure(
        "kitty_placeholder_refresh",
        10,
        iters,
        format!("{placements} runs, rows dirty"),
        |_| {
            black_box(kitty.refresh(&mut term, true, false));
        },
    )
}

/// Zero-overhead guard: placement refresh on a pane that never used Kitty graphics.
fn bench_kitty_idle_refresh(iters: usize) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    term.vt_write(&build_telescope_ansi(0));
    let mut kitty = PaneKitty::default();
    measure(
        "kitty_idle_refresh",
        10,
        iters,
        "no images, rows dirty".to_string(),
        |_| {
            black_box(kitty.refresh(&mut term, true, false));
        },
    )
}

fn bench_vt_snapshot_osc8(iters: usize) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let mut samples = Vec::with_capacity(iters);
    for i in 0..(10 + iters) {
        let bytes = build_osc8_ansi(i);
        term.vt_write(&bytes);
        let t0 = Instant::now();
        let snap = term.snapshot_dirty(false).expect("dirty frame");
        let uri = term.hyperlink_at_viewport(10, 5);
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if i >= 10 {
            samples.push(elapsed);
        }
        black_box((snap, uri));
    }
    summarize(
        "vt_snapshot_osc8_hyperlinks",
        samples,
        "20 link rows + lookup".to_string(),
    )
}

fn bench_ipc_wire(iters: usize) -> (BenchResult, BenchResult) {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    term.vt_write(&build_telescope_ansi(0));
    let dirty = term.snapshot_dirty(true).expect("full frame");
    let mut wire_bytes = Vec::with_capacity(64 * 1024);

    let enc = measure(
        "ipc_wire_encode_telescope",
        10,
        iters,
        String::new(),
        |_| {
            wire_bytes.clear();
            let upd = dirty_frame_to_wire(
                PaneId(1),
                &dirty,
                iskra_vt::Scrollbar {
                    total: u64::from(ROWS),
                    offset: 0,
                    len: u64::from(ROWS),
                },
                0b00011,
                true,
                None,
                None,
            );
            encode_frame(&ServerMsg::FrameUpdate(upd), &mut wire_bytes).expect("encode");
            black_box(wire_bytes.len());
        },
    );
    let wire_len = wire_bytes.len();
    let enc = BenchResult {
        note: format!("{:.1}KB wire", wire_len as f64 / 1024.0),
        ..enc
    };

    let mut frame = Frame::blank(COLS, ROWS, dirty.default_fg, dirty.default_bg);
    let mut reader = FrameReader::new();
    let dec = measure(
        "ipc_wire_decode_apply",
        10,
        iters,
        format!("{:.1}KB wire", wire_len as f64 / 1024.0),
        |_| {
            let mut slice = wire_bytes.as_slice();
            reader.read_available(&mut slice).expect("read");
            let Some(ServerMsg::FrameUpdate(upd)) =
                reader.next_message::<ServerMsg>().expect("dec")
            else {
                panic!("expected FrameUpdate");
            };
            apply_wire_update(&mut frame, upd);
            black_box(frame.cells.len());
        },
    );

    (enc, dec)
}

/// One-line scroll of a full screen of syntax-colored lines (`less`, `Ctrl+e`, log tail), through
/// snapshot -> encode -> decode -> apply, with and without `RowShadow` scroll reuse.
fn bench_scroll_one_line(iters: usize, reuse: bool) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let mut line = 0usize;
    let mut next_line = |term: &mut Terminal| {
        let s = format!(
            "\x1b[38;5;{}mfn\x1b[0m handler_{line}(\x1b[33mreq\x1b[0m: &Request) -> \x1b[36mResult\x1b[0m<Response> {{ // line {line} {}\r\n",
            line % 200 + 16,
            "x".repeat(line % 90)
        );
        line += 1;
        term.vt_write(s.as_bytes());
    };
    for _ in 0..ROWS {
        next_line(&mut term);
    }
    let mut shadow = RowShadow::default();
    let mut first = term.snapshot_dirty(true).expect("full frame");
    shadow.apply(&mut first, true);
    let mut frame = Frame::blank(COLS, ROWS, first.default_fg, first.default_bg);
    frame.apply_dirty_rows(first);

    let sb = iskra_vt::Scrollbar {
        total: u64::from(ROWS),
        offset: 0,
        len: u64::from(ROWS),
    };
    let mut wire_bytes = Vec::with_capacity(64 * 1024);
    let mut reader = FrameReader::new();
    let (mut copies, mut encoded) = (0usize, 0usize);
    let name = if reuse {
        "scroll_one_line_pipeline_reuse"
    } else {
        "scroll_one_line_pipeline_plain"
    };
    let r = measure(name, 10, iters, String::new(), |_| {
        next_line(&mut term);
        let mut dirty = term.snapshot_dirty(false).expect("scroll is dirty");
        if reuse {
            shadow.plan(&mut dirty, false);
        }
        copies = dirty.row_copies.len();
        encoded = dirty.dirty_rows.len();
        wire_bytes.clear();
        let upd = dirty_frame_to_wire(PaneId(1), &dirty, sb, 0, false, None, None);
        if reuse {
            shadow.commit_owned(dirty);
        }
        encode_frame(&ServerMsg::FrameUpdate(upd), &mut wire_bytes).expect("encode");
        let mut slice = wire_bytes.as_slice();
        reader.read_available(&mut slice).expect("read");
        let Some(ServerMsg::FrameUpdate(upd)) = reader.next_message::<ServerMsg>().expect("dec")
        else {
            panic!("expected FrameUpdate");
        };
        apply_wire_update(&mut frame, upd);
        black_box(frame.cells.len());
    });
    BenchResult {
        note: format!(
            "{:.1}KB wire, {copies} copied/{encoded} encoded rows",
            wire_bytes.len() as f64 / 1024.0
        ),
        ..r
    }
}

/// Non-scroll sparse update (4 dirty rows on a 220×68 screen) through `RowShadow::apply`,
/// guarding against full-viewport HashMap rebuild regressions on ordinary prompt/status updates.
fn bench_row_shadow_sparse(iters: usize) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let frame_ansi = build_telescope_ansi(0);
    term.vt_write(&frame_ansi);
    let mut shadow = RowShadow::default();
    let mut first = term.snapshot_dirty(true).expect("full frame");
    shadow.apply(&mut first, true);

    let mut tick = 0u32;
    let mut copies = 0usize;
    let mut dirty_rows = 0usize;
    let r = measure("row_shadow_sparse_update", 10, iters, String::new(), |_| {
        tick = tick.wrapping_add(1);
        let update = format!(
            "\x1b[1;1Hstatus tick={tick:06}\x1b[K\
                 \x1b[20;5Hcursor={tick:06}\x1b[K\
                 \x1b[40;5Hmetric={tick:06}\x1b[K\
                 \x1b[68;1Hfooter={tick:06}\x1b[K"
        );
        term.vt_write(update.as_bytes());
        let mut dirty = term.snapshot_dirty(false).expect("sparse dirty");
        shadow.apply(&mut dirty, false);
        copies = dirty.row_copies.len();
        dirty_rows = dirty.dirty_rows.len();
        black_box((copies, dirty_rows));
    });
    BenchResult {
        note: format!("{dirty_rows} dirty rows, {copies} copies"),
        ..r
    }
}

/// ESC-heavy ANSI output containing an in-band `OSC 7502` turn (`begin` + `data` + `end`),
/// measuring the shared scanner + split-write cursor mark path.
fn bench_osc7502_scan_and_mark(iters: usize) -> BenchResult {
    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let mut payload = Vec::with_capacity(8192);
    payload.extend_from_slice(b"\x1b[H\x1b]7502;t=begin:id=bench:app=claude-code\x1b\\");
    for i in 0..24 {
        payload.extend_from_slice(
            format!(
                "\x1b[38;5;{}mline {i:02}\x1b[0m: \x1b[36mfn\x1b[0m run() -> \x1b[33mResult\x1b[0m<()> {{ ok }}\r\n",
                16 + (i * 7) % 200
            )
            .as_bytes(),
        );
    }
    payload.extend_from_slice(
        b"\x1b]7502;t=data:id=bench:seq=0:d=SSBmaXhlZCB0aGUgYnVnIGFuZCBhZGRlZCBhIHJlZ3Jlc3Npb24gdGVzdC4K\x1b\\",
    );
    payload.extend_from_slice(b"\x1b]7502;t=end:id=bench:n=44\x1b\\");

    let mut marks_created = 0usize;
    let r = measure(
        "osc7502_scan_and_mark",
        10,
        iters,
        format!("{}B ESC+OSC7502 chunk", payload.len()),
        |_| {
            term.vt_write(&payload);
            let events = term.take_events();
            marks_created = 0;
            for ev in events {
                if let iskra_vt::TerminalEvent::AgentTurn(
                    iskra_vt::TurnMessage::Begin { mark: Some(m), .. }
                    | iskra_vt::TurnMessage::End { mark: Some(m), .. },
                ) = ev
                {
                    marks_created += 1;
                    term.release_mark(m);
                }
            }
            black_box(marks_created);
        },
    );
    BenchResult {
        note: format!(
            "{}B chunk, {marks_created} tracked marks/iter",
            payload.len()
        ),
        ..r
    }
}

/// End-to-end server burst with `ClientMsg::DisplayRefresh` (60 Hz) and unprompted output settle,
/// guarding display-rate pacing and FrameAck coalescing.
fn bench_server_paced_display_refresh(iters: usize) -> BenchResult {
    let runs = (iters / 20).clamp(3, 8);
    let srv = TestServer::start();
    let mut stream = srv.connect();
    write_frame_blocking(
        &mut stream,
        &ClientMsg::DisplayRefresh { millihertz: 60_000 },
    )
    .expect("display refresh");
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Attach {
            session: Some("bench-paced".to_string()),
            viewport: WireViewport::for_grid(COLS, ROWS, CELL_W_PX, CELL_H_PX),
        },
    )
    .expect("attach");
    let pane = match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("attached") {
        Some(ServerMsg::Attached { pane, .. }) => pane,
        other => panic!("expected Attached, got {other:?}"),
    };
    let _ = read_frame_blocking::<_, ServerMsg>(&mut stream).expect("layout");
    if let Some(ServerMsg::FrameUpdate(upd)) =
        read_frame_blocking::<_, ServerMsg>(&mut stream).expect("init frame")
        && upd.seq != 0
    {
        write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq: upd.seq }).expect("ack");
    }

    let mut samples = Vec::with_capacity(runs);
    let mut total_frames = 0usize;
    let mut frame = Frame::blank(
        COLS,
        ROWS,
        iskra_vt::Rgb::new(220, 220, 220),
        iskra_vt::Rgb::new(20, 20, 20),
    );
    for run in 0..(1 + runs) {
        let marker = format!("PACED_DONE_{run}");
        // Unprompted burst without DEC 2026 so DisplayRefresh + OUTPUT_SETTLE both engage.
        let cmd = format!(
            "i=0; while [ $i -lt 40 ]; do \
               printf 'line %02d payload -> a::b == c\\n' \"$i\"; \
               i=$((i+1)); \
             done; printf 'PACED_%s_%s\\n' DONE {run}\n"
        );
        let t0 = Instant::now();
        write_frame_blocking(
            &mut stream,
            &ClientMsg::SendText {
                pane,
                text: cmd,
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .expect("send");

        let mut frames = 0usize;
        let mut saw_marker = false;
        let run_deadline = Instant::now() + Duration::from_secs(3);
        while !saw_marker && Instant::now() < run_deadline {
            match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("read") {
                Some(ServerMsg::FrameUpdate(upd)) => {
                    let seq = upd.seq;
                    apply_wire_update(&mut frame, upd);
                    frames += 1;
                    if seq != 0 {
                        write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq })
                            .expect("ack");
                    }
                    let screen: String = (0..frame.rows as usize)
                        .map(|r| {
                            let row = &frame.cells
                                [r * frame.cols as usize..(r + 1) * frame.cols as usize];
                            row.iter().map(|c| c.text.as_str()).collect::<String>()
                        })
                        .collect();
                    if screen.contains(&marker) {
                        saw_marker = true;
                    }
                }
                Some(_) => continue,
                None => panic!("server closed during paced bench"),
            }
        }
        assert!(saw_marker, "timed out waiting for {marker}");
        if run >= 1 {
            samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            total_frames += frames;
        }
    }

    drop(stream);
    drop(srv);

    summarize(
        "server_paced_display_refresh",
        samples,
        format!(
            "60Hz DisplayRefresh + OUTPUT_SETTLE, avg {:.1} frames/burst",
            total_frames as f64 / runs as f64
        ),
    )
}

fn bench_text_shaping(iters: usize) -> Vec<BenchResult> {
    if FontSystem::new().db().is_empty() {
        eprintln!(
            "[iskra-bench] skipping text_shape_* benchmarks (no system fonts available in this environment)"
        );
        return Vec::new();
    }

    let mut term = Terminal::new(COLS, ROWS, CELL_W_PX, CELL_H_PX).expect("terminal init");
    let frames: Vec<Frame> = (0..6)
        .map(|step| {
            term.vt_write(&build_telescope_ansi(step));
            term.snapshot_frame()
        })
        .collect();

    let mut engine = TextEngine::new(12.0, 1.0);
    let m = engine.metrics();

    let shape_all = |eng: &mut TextEngine, f: &Frame| -> usize {
        let mut count = 0usize;
        let cols = f.cols as usize;
        for r in 0..f.rows as usize {
            let row = &f.cells[r * cols..(r + 1) * cols];
            eng.emit_row_with_hash(
                row,
                f.row_hash(r),
                0.0,
                r as f32 * m.height,
                |x, y, e, c| {
                    count += 1;
                    black_box((x, y, e.x, c[0]));
                },
            );
        }
        count
    };

    // Prime caches once.
    black_box(shape_all(&mut engine, &frames[0]));
    let _ = engine.take_stats();

    // 1. All 68 rows hit row_cache.
    let hit = measure(
        "text_shape_row_cache_hit",
        10,
        iters,
        format!("{ROWS}/{ROWS} cached"),
        |_| {
            black_box(shape_all(&mut engine, &frames[0]));
        },
    );
    let _ = engine.take_stats();

    // 2. Vertical half-page scroll (Ctrl+d): rows shift up by 34, testing content-addressed row reuse.
    let mut shifted = frames[0].clone();
    let cols = shifted.cols as usize;
    let half = (ROWS as usize / 2) * cols;
    shifted.cells.rotate_left(half);
    shifted.refresh_row_metadata();
    let scroll = measure(
        "text_shape_vertical_scroll",
        10,
        iters,
        "content-addressed Ctrl+d".to_string(),
        |i| {
            let f = if i.is_multiple_of(2) {
                &frames[0]
            } else {
                &shifted
            };
            black_box(shape_all(&mut engine, f));
        },
    );
    let _ = engine.take_stats();

    // 3. Telescope split-scroll: left filename column changes every iteration (row_cache misses),
    //    while right preview column reuses ascii_cache + char_cache + ligature run_cache.
    //    Build unique left-column frames so row_cache genuinely misses every single iteration!
    let split_iters = iters.min(60);
    let split_frames: Vec<Frame> = (0..(10 + split_iters))
        .map(|step| {
            term.vt_write(&build_telescope_ansi(step));
            term.snapshot_frame()
        })
        .collect();
    let _ = engine.take_stats();
    let mut last_hb = 0u32;
    let mut last_fast = 0u32;
    let mut samples = Vec::with_capacity(split_iters);
    for (idx, f) in split_frames.iter().enumerate() {
        let t0 = Instant::now();
        let count = shape_all(&mut engine, f);
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        let st = engine.take_stats();
        if idx >= 10 {
            samples.push(elapsed);
            last_hb = st.harfbuzz_runs;
            last_fast = st.ascii_fast_runs;
        }
        black_box(count);
    }
    let split = summarize(
        "text_shape_telescope_split_scroll",
        samples,
        format!("fast={last_fast} hb={last_hb}"),
    );

    vec![hit, scroll, split]
}

fn bench_server_e2e(iters: usize) -> BenchResult {
    let runs = (iters / 12).clamp(5, 15);
    let srv = TestServer::start();
    let mut stream = srv.connect();
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Attach {
            session: Some("bench".to_string()),
            viewport: WireViewport::for_grid(COLS, ROWS, CELL_W_PX, CELL_H_PX),
        },
    )
    .expect("attach");
    let pane = match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("attached") {
        Some(ServerMsg::Attached { pane, .. }) => pane,
        other => panic!("expected Attached, got {other:?}"),
    };
    // Drain initial LayoutUpdate + full FrameUpdate and ack it.
    let _ = read_frame_blocking::<_, ServerMsg>(&mut stream).expect("layout");
    if let Some(ServerMsg::FrameUpdate(upd)) =
        read_frame_blocking::<_, ServerMsg>(&mut stream).expect("init frame")
        && upd.seq != 0
    {
        write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq: upd.seq }).expect("ack");
    }

    let mut samples = Vec::with_capacity(runs);
    let mut total_frames = 0usize;
    let mut frame_buf = Frame::blank(
        COLS,
        ROWS,
        iskra_vt::Rgb::new(220, 215, 186),
        iskra_vt::Rgb::new(31, 31, 40),
    );
    for run in 0..(2 + runs) {
        let marker = format!("BENCH_DONE_{run}");
        // Split the marker in printf args so shell echo never triggers a false match before execution.
        let cmd = format!(
            "i=0; while [ $i -lt 15 ]; do \
               printf '\\033[?2026h\\033[H'; \
               j=0; while [ $j -lt 55 ]; do \
                 printf 'row %02d burst %02d -> foo::bar == baz // sha256-abcdef0123456789\\033[K\\n' \"$j\" \"$i\"; \
                 j=$((j+1)); \
               done; \
               printf '\\033[?2026l'; \
               i=$((i+1)); \
             done; printf 'BENCH_%s_%s\\n' DONE {run}\n"
        );
        let t0 = Instant::now();
        write_frame_blocking(
            &mut stream,
            &ClientMsg::SendText {
                pane,
                text: cmd,
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .expect("send");
        let mut run_frames = 0usize;
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("read msg") {
                Some(ServerMsg::FrameUpdate(upd)) => {
                    let seq = upd.seq;
                    apply_wire_update(&mut frame_buf, upd);
                    run_frames += 1;
                    if seq != 0 {
                        write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq })
                            .expect("ack");
                    }
                    // Check if sentinel appeared in the viewport.
                    let found = (0..ROWS as usize).any(|r| {
                        let start = r * COLS as usize;
                        let line: String = frame_buf.cells[start..start + COLS as usize]
                            .iter()
                            .map(|c| c.text.as_str())
                            .collect();
                        line.contains(&marker)
                    });
                    if found {
                        break;
                    }
                }
                Some(_) => {}
                None => panic!("server closed prematurely"),
            }
        }
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if run >= 2 {
            samples.push(elapsed);
            total_frames += run_frames;
        }
    }

    drop(stream);
    drop(srv);

    summarize(
        "server_e2e_frame_ack_burst",
        samples,
        format!("15 bursts (~{} frames/run)", total_frames / runs.max(1)),
    )
}

/// Single-character interactive `KeyInput` -> PTY echo -> `libghostty-vt` -> `WireFrameUpdate`
/// -> decode + `apply_dirty_rows` (+ `TextEngine` shaping when fonts are available).
/// Modeled on `buntec/key-to-photon` (<https://github.com/buntec/key-to-photon>).
fn bench_server_key_to_frame(iters: usize) -> BenchResult {
    let runs = iters.clamp(20, 80);
    let srv = TestServer::start();
    let mut stream = srv.connect();
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Attach {
            session: Some("k2f".to_string()),
            viewport: WireViewport::for_grid(COLS, ROWS, CELL_W_PX, CELL_H_PX),
        },
    )
    .expect("attach");
    let pane = match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("attached") {
        Some(ServerMsg::Attached { pane, .. }) => pane,
        other => panic!("expected Attached, got {other:?}"),
    };
    let _ = read_frame_blocking::<_, ServerMsg>(&mut stream).expect("layout");
    let mut frame_buf = Frame::blank(
        COLS,
        ROWS,
        iskra_vt::Rgb::new(220, 215, 186),
        iskra_vt::Rgb::new(31, 31, 40),
    );
    if let Some(ServerMsg::FrameUpdate(upd)) =
        read_frame_blocking::<_, ServerMsg>(&mut stream).expect("init frame")
    {
        let seq = upd.seq;
        apply_wire_update(&mut frame_buf, upd);
        if seq != 0 {
            write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq }).expect("ack");
        }
    }

    // Put the PTY into raw immediate-echo mode via `cat` (no shell prompt interference) so
    // every single keystroke echoes immediately back as 1 dirty row, like typing at a prompt.
    write_frame_blocking(
        &mut stream,
        &ClientMsg::SendText {
            pane,
            text: "stty -icanon echo; printf 'K2F_%s\\n' READY; cat >/dev/null\n".to_string(),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        },
    )
    .expect("setup echo");
    loop {
        if let Some(ServerMsg::FrameUpdate(upd)) =
            read_frame_blocking::<_, ServerMsg>(&mut stream).expect("setup read")
        {
            let seq = upd.seq;
            apply_wire_update(&mut frame_buf, upd);
            if seq != 0 {
                write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq }).expect("ack");
            }
            let ready = (0..ROWS as usize).any(|r| {
                let start = r * COLS as usize;
                let line: String = frame_buf.cells[start..start + COLS as usize]
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect();
                line.contains("K2F_READY")
            });
            if ready {
                break;
            }
        }
    }

    let mut engine = (!FontSystem::new().db().is_empty()).then(|| TextEngine::new(12.0, 1.0));
    let mut glyphs = Vec::with_capacity(4096);
    if let Some(ref mut eng) = engine {
        let m = eng.metrics();
        for r in 0..ROWS as usize {
            let row = &frame_buf.cells[r * COLS as usize..(r + 1) * COLS as usize];
            eng.shape_row_with_hash(
                pane.0,
                r,
                row,
                frame_buf.row_hash(r),
                0.0,
                r as f32 * m.height,
                &mut glyphs,
            );
        }
    }

    let mut samples = Vec::with_capacity(runs);
    let mut total_dirty_rows = 0usize;
    let mut total_wire_runs = 0usize;
    for i in 0..(10 + runs) {
        // Alternate 'a' / 'b' so every keystroke visibly mutates the cell under the cursor.
        let (key, ch) = if i % 2 == 0 {
            (Key::KeyA, 'a')
        } else {
            (Key::KeyB, 'b')
        };
        let mut ch_buf = [0u8; 4];
        let ch_str = ch.encode_utf8(&mut ch_buf);
        let key_msg = ClientMsg::KeyInput {
            pane,
            event: WireKeyEvent {
                action: WireKeyAction::Press,
                key: key as i32,
                mods: 0,
                consumed_mods: 0,
                composing: false,
                utf8: Some(ch_str.to_string()),
                unshifted_codepoint: ch as u32,
            },
        };
        let t0 = Instant::now();
        write_frame_blocking(&mut stream, &key_msg).expect("send key");
        let (dirty_rows, wire_runs) = loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("read key frame") {
                Some(ServerMsg::FrameUpdate(upd)) => {
                    let seq = upd.seq;
                    let dr = upd.dirty_row_count as usize;
                    let wr = iskra_proto::rows_blob::count_runs(&upd.rows_blob);
                    apply_wire_update(&mut frame_buf, upd);
                    if let Some(ref mut eng) = engine {
                        glyphs.clear();
                        let m = eng.metrics();
                        for r in 0..ROWS as usize {
                            let row = &frame_buf.cells[r * COLS as usize..(r + 1) * COLS as usize];
                            eng.shape_row_with_hash(
                                pane.0,
                                r,
                                row,
                                frame_buf.row_hash(r),
                                0.0,
                                r as f32 * m.height,
                                &mut glyphs,
                            );
                        }
                        black_box(glyphs.len());
                    }
                    if seq != 0 {
                        write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq })
                            .expect("ack");
                    }
                    break (dr, wr);
                }
                Some(_) => {}
                None => panic!("server closed prematurely"),
            }
        };
        let elapsed = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if i >= 10 {
            samples.push(elapsed);
            total_dirty_rows += dirty_rows;
            total_wire_runs += wire_runs;
        }
    }

    drop(stream);
    drop(srv);

    let shaped_tag = if engine.is_some() { "+shape" } else { "" };
    summarize(
        "server_key_to_frame_single_char",
        samples,
        format!(
            "1-char echo{shaped_tag} (~{:.1} dirty rows, ~{:.1} runs)",
            total_dirty_rows as f64 / runs as f64,
            total_wire_runs as f64 / runs as f64
        ),
    )
}

/// A viewer for the benches that read more than one socket, or wait for something no frame
/// carries: frames are applied and acknowledged as they arrive, as a GUI does. A frame left
/// unacknowledged holds back the pane's next frame for every viewer (1-in-flight pacing), which
/// is what a blocking read on one socket at a time would do to the other.
struct BenchViewer {
    stream: UnixStream,
    reader: FrameReader,
    out: Vec<u8>,
    frame: Frame,
    pane: PaneId,
    /// `scrollbar.offset` of the latest frame.
    offset: u64,
    frames: usize,
    /// Encoded rows received, in bytes.
    frame_bytes: usize,
    bells: usize,
}

impl BenchViewer {
    /// Attach to `session` (created if missing) at the bench grid size.
    fn attach(srv: &TestServer, session: &str) -> Self {
        let mut stream = srv.connect();
        write_frame_blocking(
            &mut stream,
            &ClientMsg::Attach {
                session: Some(session.to_string()),
                viewport: WireViewport::for_grid(COLS, ROWS, CELL_W_PX, CELL_H_PX),
            },
        )
        .expect("attach");
        let pane = loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("attached") {
                Some(ServerMsg::Attached { pane, .. }) => break pane,
                Some(_) => {}
                None => panic!("server closed before Attached"),
            }
        };
        stream.set_nonblocking(true).expect("nonblocking");
        Self {
            stream,
            reader: FrameReader::new(),
            out: Vec::new(),
            frame: Frame::blank(
                COLS,
                ROWS,
                iskra_vt::Rgb::new(220, 215, 186),
                iskra_vt::Rgb::new(31, 31, 40),
            ),
            pane,
            offset: 0,
            frames: 0,
            frame_bytes: 0,
            bells: 0,
        }
    }

    fn send(&mut self, msg: &ClientMsg) {
        self.out.clear();
        encode_frame(msg, &mut self.out).expect("encode");
        let mut sent = 0;
        while sent < self.out.len() {
            match self.stream.write(&self.out[sent..]) {
                Ok(n) => sent += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::yield_now();
                }
                Err(e) => panic!("send to server: {e}"),
            }
        }
    }

    fn send_text(&mut self, text: String) {
        let pane = self.pane;
        self.send(&ClientMsg::SendText {
            pane,
            text,
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        });
    }

    /// Handle every message that has arrived. Returns whether there was one.
    fn pump(&mut self) -> bool {
        let mut progressed = false;
        loop {
            let status = self.reader.read_step(&mut self.stream).expect("read");
            while let Some(msg) = self.reader.next_message::<ServerMsg>().expect("decode") {
                progressed = true;
                match msg {
                    ServerMsg::FrameUpdate(upd) => {
                        let seq = upd.seq;
                        self.offset = upd.scrollbar.offset;
                        self.frames += 1;
                        self.frame_bytes += upd.rows_blob.len();
                        apply_wire_update(&mut self.frame, upd);
                        if seq != 0 {
                            self.send(&ClientMsg::FrameAck { seq });
                        }
                    }
                    ServerMsg::Bell { .. } => self.bells += 1,
                    _ => {}
                }
            }
            match status {
                ReadStatus::BufferFull => {}
                ReadStatus::WouldBlock => return progressed,
                ReadStatus::Eof => panic!("server closed during bench"),
            }
        }
    }

    fn row_text(&self, row: usize) -> String {
        let cols = self.frame.cols as usize;
        self.frame.cells[row * cols..(row + 1) * cols]
            .iter()
            .map(|c| c.text.as_str())
            .collect()
    }

    fn screen_contains(&self, needle: &str) -> bool {
        (0..self.frame.rows as usize).any(|r| self.row_text(r).contains(needle))
    }

    /// Whether the row the cursor is on contains `needle` (`false` with the cursor off screen).
    fn cursor_row_contains(&self, needle: &str) -> bool {
        self.frame
            .cursor
            .as_ref()
            .is_some_and(|c| self.row_text(c.y as usize).contains(needle))
    }
}

/// Pump every viewer until `done` holds. `done` is checked again only after a message arrived.
fn pump_until(
    what: &str,
    viewers: &mut [&mut BenchViewer],
    mut done: impl FnMut(&[&mut BenchViewer]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut check = true;
    loop {
        if check && done(viewers) {
            return;
        }
        check = false;
        for v in viewers.iter_mut() {
            check |= v.pump();
        }
        if !check {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }
}

/// Two viewers of one pane: one moves its scroll position by a line inside history, then the
/// other types a character. Returns the time until the first has the frame for its new position,
/// and the time from the keystroke until the second has the echo on screen.
///
/// The second number is where a scroll by one viewer costs another: whatever the scroll left
/// behind (a moved viewport, consumed dirty state) is paid by the next frame of live output.
fn bench_server_scroll_two_viewers(iters: usize) -> (BenchResult, BenchResult) {
    const WARMUP: usize = 10;
    let runs = iters.clamp(20, 80);
    let srv = TestServer::start();
    let mut scroller = BenchViewer::attach(&srv, "bench-view");
    let mut typist = BenchViewer::attach(&srv, "bench-view");
    let pane = scroller.pane;
    assert_eq!(typist.pane, pane, "both viewers attach to the same pane");

    // 300 lines of history, then raw echo through `cat` as in the key-to-frame bench.
    scroller.send_text(
        "i=0; while [ $i -lt 300 ]; do \
           printf '\\033[38;5;110mhistory\\033[0m line %03d -> foo::bar == baz\\n' \"$i\"; \
           i=$((i+1)); \
         done; stty -icanon echo; printf 'VIEW_%s\\n' READY; cat >/dev/null\n"
            .to_string(),
    );
    pump_until(
        "history and echo mode",
        &mut [&mut scroller, &mut typist],
        |v| v.iter().all(|v| v.screen_contains("VIEW_READY")),
    );

    let mut scroll_samples = Vec::with_capacity(runs);
    let mut echo_samples = Vec::with_capacity(runs);
    let mut typed = String::new();
    for i in 0..(WARMUP + runs) {
        // Two rows deep in history, a line apart, so the scrolled view never shows live rows.
        let row = 10 + (i % 2) as u64;
        let (key, ch) = if i % 2 == 0 {
            (Key::KeyA, 'a')
        } else {
            (Key::KeyB, 'b')
        };
        typed.push(ch);

        let t0 = Instant::now();
        scroller.send(&ClientMsg::ScrollToRow { pane, row });
        pump_until(
            "the scrolled frame",
            &mut [&mut scroller, &mut typist],
            |v| v[0].offset == row,
        );
        let t1 = Instant::now();
        typist.send(&ClientMsg::KeyInput {
            pane,
            event: WireKeyEvent {
                action: WireKeyAction::Press,
                key: key as i32,
                mods: 0,
                consumed_mods: 0,
                composing: false,
                utf8: Some(ch.to_string()),
                unshifted_codepoint: ch as u32,
            },
        });
        pump_until("the echo", &mut [&mut scroller, &mut typist], |v| {
            v[1].cursor_row_contains(&typed)
        });
        let t2 = Instant::now();

        if i >= WARMUP {
            scroll_samples.push((t1 - t0).as_secs_f64() * 1_000_000.0);
            echo_samples.push((t2 - t1).as_secs_f64() * 1_000_000.0);
        }
    }

    let total = (WARMUP + runs) as f64;
    let note = format!(
        "avg frames/iter: scroller {:.1}, typist {:.1}",
        scroller.frames as f64 / total,
        typist.frames as f64 / total
    );
    drop(scroller);
    drop(typist);
    drop(srv);

    (
        summarize(
            "server_scroll_line_two_viewers",
            scroll_samples,
            format!("ScrollToRow by 1 in history -> own frame; {note}"),
        ),
        summarize(
            "server_echo_after_peer_scroll",
            echo_samples,
            format!("1-char echo to the other viewer after that scroll; {note}"),
        ),
    )
}

/// The usual way back from history: the only viewer scrolls three lines up, then types a
/// character. The time from the keystroke until the echo is on its screen, which covers the
/// frame that takes the viewer back to the bottom and the one with the echo.
fn bench_server_type_after_scroll(iters: usize) -> BenchResult {
    const WARMUP: usize = 10;
    let runs = iters.clamp(20, 80);
    let srv = TestServer::start();
    let mut viewer = BenchViewer::attach(&srv, "bench-return");
    let pane = viewer.pane;

    viewer.send_text(
        "i=0; while [ $i -lt 300 ]; do \
           printf '\\033[38;5;110mhistory\\033[0m line %03d -> foo::bar == baz\\n' \"$i\"; \
           i=$((i+1)); \
         done; stty -icanon echo; printf 'RETURN_%s\\n' READY; cat >/dev/null\n"
            .to_string(),
    );
    pump_until("history and echo mode", &mut [&mut viewer], |v| {
        v[0].screen_contains("RETURN_READY")
    });

    let mut samples = Vec::with_capacity(runs);
    let mut wire_bytes = 0usize;
    let mut typed = String::new();
    for i in 0..(WARMUP + runs) {
        let (key, ch) = if i % 2 == 0 {
            (Key::KeyA, 'a')
        } else {
            (Key::KeyB, 'b')
        };
        typed.push(ch);
        let bottom = viewer.offset;
        viewer.send(&ClientMsg::Scroll { pane, delta: -3 });
        pump_until("three lines of history", &mut [&mut viewer], |v| {
            v[0].offset + 3 == bottom
        });

        let bytes = viewer.frame_bytes;
        let t0 = Instant::now();
        viewer.send(&ClientMsg::KeyInput {
            pane,
            event: WireKeyEvent {
                action: WireKeyAction::Press,
                key: key as i32,
                mods: 0,
                consumed_mods: 0,
                composing: false,
                utf8: Some(ch.to_string()),
                unshifted_codepoint: ch as u32,
            },
        });
        pump_until("the echo", &mut [&mut viewer], |v| {
            v[0].cursor_row_contains(&typed)
        });
        if i >= WARMUP {
            samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            wire_bytes += viewer.frame_bytes - bytes;
        }
    }

    drop(viewer);
    drop(srv);

    summarize(
        "server_type_after_scroll",
        samples,
        format!(
            "3 lines up, then a 1-char echo; {:.1}KB of rows on the wire",
            wire_bytes as f64 / runs as f64 / 1024.0
        ),
    )
}

/// A burst of output in a pane whose only viewer is parked in history: the time from sending the
/// command until the server has parsed all of it (a bell ends the burst, since a parked viewer
/// never sees the last line).
///
/// With `pruned`, scrollback is short and already full and the viewer is parked at its top, so
/// every line of output discards the row the viewer is on and its content keeps moving.
fn bench_server_flood_parked_viewer(iters: usize, pruned: bool) -> BenchResult {
    // 64 lines per `printf`, 100 times. Without `pruned`, every run together must stay below
    // the default scrollback limit, or the parked row would start to be discarded halfway.
    const LINES_PER_RUN: usize = 64 * 100;
    let runs = (iters / 20).clamp(3, 8);
    let srv = if pruned {
        TestServer::start_with_config("[terminal]\nscrollback_lines = 2000\n")
    } else {
        TestServer::start()
    };
    let mut viewer = BenchViewer::attach(&srv, "bench-parked");
    let pane = viewer.pane;

    viewer.send_text(
        "i=0; while [ $i -lt 300 ]; do \
           printf 'history line %03d -> foo::bar == baz\\n' \"$i\"; \
           i=$((i+1)); \
         done; printf 'FLOOD_%s\\n' READY\n"
            .to_string(),
    );
    pump_until("history", &mut [&mut viewer], |v| {
        v[0].screen_contains("FLOOD_READY")
    });
    let parked_at = if pruned { 0 } else { 10 };
    viewer.send(&ClientMsg::ScrollToRow {
        pane,
        row: parked_at,
    });
    pump_until("the parked frame", &mut [&mut viewer], |v| {
        v[0].offset == parked_at
    });

    let mut samples = Vec::with_capacity(runs);
    let mut total_frames = 0usize;
    for run in 0..(1 + runs) {
        let bells = viewer.bells;
        let frames = viewer.frames;
        let t0 = Instant::now();
        viewer.send_text(
            "s='flood line -> foo::bar == baz // sha256-abcdef0123456789\\n'; \
             s=\"$s$s$s$s$s$s$s$s\"; s=\"$s$s$s$s$s$s$s$s\"; \
             i=0; while [ $i -lt 100 ]; do printf \"$s\"; i=$((i+1)); done; printf '\\a'\n"
                .to_string(),
        );
        pump_until("the bell after the flood", &mut [&mut viewer], |v| {
            v[0].bells > bells
        });
        if run >= 1 {
            samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            total_frames += viewer.frames - frames;
        }
    }

    drop(viewer);
    drop(srv);

    let (name, parked) = if pruned {
        (
            "server_flood_parked_viewer_pruned",
            "top of a full 2000-line scrollback",
        )
    } else {
        ("server_flood_parked_viewer", "history row 10")
    };
    summarize(
        name,
        samples,
        format!(
            "{LINES_PER_RUN} lines, viewer parked at {parked}, avg {:.1} frames/run",
            total_frames as f64 / runs as f64
        ),
    )
}

fn serialize_json(results: &[BenchResult]) -> String {
    // A nanosecond is precise enough, and keeps saved baselines readable.
    let us = |v: f64| (v * 1000.0).round() / 1000.0;
    let benchmarks: Vec<Value> = results
        .iter()
        .map(|r| {
            json!({
                "name": r.name,
                "iters": r.iters,
                "mean_us": us(r.mean_us),
                "p50_us": us(r.p50_us),
                "p95_us": us(r.p95_us),
                "p99_us": us(r.p99_us),
            })
        })
        .collect();
    format!("{:#}\n", json!({ "benchmarks": benchmarks }))
}

/// The p50 of each benchmark in a baseline file that `serialize_json` wrote.
fn parse_baseline_json(input: &str) -> Result<BTreeMap<String, f64>, String> {
    let root: Value = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let benchmarks = root["benchmarks"]
        .as_array()
        .filter(|b| !b.is_empty())
        .ok_or("baseline JSON contained no benchmark entries")?;
    benchmarks
        .iter()
        .map(|b| {
            let name = b["name"]
                .as_str()
                .ok_or_else(|| format!("missing name in entry: {b}"))?;
            let p50 = b["p50_us"]
                .as_f64()
                .ok_or_else(|| format!("missing p50_us in entry: {b}"))?;
            Ok((name.to_string(), p50))
        })
        .collect()
}

/// The benchmarks of `baseline` that `--filter` wants and that have no result.
fn not_run<'a>(
    results: &[BenchResult],
    baseline: &'a BTreeMap<String, f64>,
    want: impl Fn(&str) -> bool,
) -> Vec<&'a str> {
    let ran = |name: &str| results.iter().any(|r| r.name == name);
    let names = baseline.keys().map(String::as_str);
    names.filter(|name| want(name) && !ran(name)).collect()
}

/// The p50 of each benchmark in the baseline at `path`.
fn read_baseline(path: &Path) -> Result<BTreeMap<String, f64>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read baseline {}: {e}", path.display()))?;
    parse_baseline_json(&raw).map_err(|e| format!("invalid baseline {}: {e}", path.display()))
}

fn check_regressions(
    results: &[BenchResult],
    baseline: &BTreeMap<String, f64>,
    max_regression_pct: f64,
) -> Vec<String> {
    let mut failures = Vec::new();
    for r in results {
        let Some(&base_p50) = baseline.get(&r.name) else {
            continue;
        };
        if base_p50 <= 0.0 {
            continue;
        }
        let delta_pct = ((r.p50_us - base_p50) / base_p50) * 100.0;
        if delta_pct > max_regression_pct {
            failures.push(format!(
                "{}: p50 regressed +{delta_pct:.1}% ({:.1}us -> {:.1}us, limit +{max_regression_pct:.1}%)",
                r.name, base_p50, r.p50_us
            ));
        }
    }
    failures
}

/// Run an external terminal benchmark (such as `vtebench` or `notcurses-demo`) inside an
/// isolated headless `iskra-server` pane, exercising the real PTY -> `libghostty-vt` ->
/// `WireFrameUpdate` -> decode -> `apply_dirty_rows` -> `TextEngine` shaping -> `FrameAck` loop.
fn run_external_in_iskra(
    cols: u16,
    rows: u16,
    no_shape: bool,
    dump_screen: bool,
    cmd: Vec<String>,
) -> ExitCode {
    let srv = TestServer::start();
    let mut stream = srv.connect();
    stream
        .set_read_timeout(Some(Duration::from_secs(180)))
        .expect("read timeout");

    write_frame_blocking(
        &mut stream,
        &ClientMsg::Attach {
            session: Some("extbench".to_string()),
            viewport: WireViewport::for_grid(cols, rows, CELL_W_PX, CELL_H_PX),
        },
    )
    .expect("attach");
    let init_pane = match read_frame_blocking::<_, ServerMsg>(&mut stream).expect("attached") {
        Some(ServerMsg::Attached { pane, .. }) => pane,
        other => {
            eprintln!("iskra-bench: unexpected Attach reply: {other:?}");
            return ExitCode::FAILURE;
        }
    };

    // Spawn the external benchmark directly on a fresh pane's PTY and close the initial shell pane
    // so `SessionClosed` fires the instant the benchmark process exits.
    write_frame_blocking(
        &mut stream,
        &ClientMsg::NewTab {
            session: None,
            name: Some("bench".to_string()),
            cwd: None,
            command: Some(cmd),
            focus: true,
        },
    )
    .expect("new tab");
    write_frame_blocking(
        &mut stream,
        &ClientMsg::ClosePane {
            session: None,
            pane: Some(init_pane),
        },
    )
    .expect("close init pane");

    let mut engine =
        (!no_shape && !FontSystem::new().db().is_empty()).then(|| TextEngine::new(12.0, 1.0));
    let mut glyphs = Vec::with_capacity(8192);
    let mut frame_buf = Frame::blank(
        cols,
        rows,
        iskra_vt::Rgb::new(220, 215, 186),
        iskra_vt::Rgb::new(31, 31, 40),
    );

    let t_start = Instant::now();
    let mut total_frames: u64 = 0;
    let mut total_dirty_rows: u64 = 0;
    let mut total_wire_runs: u64 = 0;
    let mut total_client_us: f64 = 0.0;
    let mut failed = false;

    loop {
        match read_frame_blocking::<_, ServerMsg>(&mut stream) {
            Ok(Some(ServerMsg::FrameUpdate(upd))) => {
                let seq = upd.seq;
                let t0 = Instant::now();
                total_frames += 1;
                total_dirty_rows += u64::from(upd.dirty_row_count);
                total_wire_runs += iskra_proto::rows_blob::count_runs(&upd.rows_blob) as u64;
                apply_wire_update(&mut frame_buf, upd);
                if let Some(ref mut eng) = engine {
                    glyphs.clear();
                    let m = eng.metrics();
                    let c = frame_buf.cols as usize;
                    for r in 0..frame_buf.rows as usize {
                        let row = &frame_buf.cells[r * c..(r + 1) * c];
                        eng.shape_row_with_hash(
                            1,
                            r,
                            row,
                            frame_buf.row_hash(r),
                            0.0,
                            r as f32 * m.height,
                            &mut glyphs,
                        );
                    }
                    black_box(glyphs.len());
                }
                total_client_us += t0.elapsed().as_secs_f64() * 1_000_000.0;
                if seq != 0
                    && write_frame_blocking(&mut stream, &ClientMsg::FrameAck { seq }).is_err()
                {
                    break;
                }
            }
            Ok(Some(ServerMsg::SessionClosed { .. })) | Ok(None) => break,
            Ok(Some(ServerMsg::Error { message })) => {
                eprintln!("iskra-bench: server error: {message}");
                failed = true;
                break;
            }
            Ok(Some(_)) => {}
            Err(e) => {
                eprintln!("iskra-bench: IPC read ended: {e}");
                failed = true;
                break;
            }
        }
    }

    let wall_s = t_start.elapsed().as_secs_f64();
    drop(stream);
    drop(srv);

    let fps = if wall_s > 0.0 {
        total_frames as f64 / wall_s
    } else {
        0.0
    };
    let avg_client_us = if total_frames > 0 {
        total_client_us / total_frames as f64
    } else {
        0.0
    };
    let shape_label = if engine.is_some() {
        "decode+apply+shape"
    } else {
        "decode+apply"
    };
    eprintln!(
        "[iskra-bench] exec ({cols}x{rows}) wall={wall_s:.2}s frames={total_frames} ({fps:.1} fps) dirty_rows={total_dirty_rows} wire_runs={total_wire_runs} {shape_label}={:.1}ms ({avg_client_us:.1}us/frame)",
        total_client_us / 1000.0
    );
    if dump_screen {
        let c = frame_buf.cols as usize;
        let mut lines: Vec<String> = (0..frame_buf.rows as usize)
            .map(|r| {
                let mut line = String::with_capacity(c);
                for cell in &frame_buf.cells[r * c..(r + 1) * c] {
                    if matches!(
                        cell.width(),
                        iskra_vt::CellWidth::SpacerTail | iskra_vt::CellWidth::SpacerHead
                    ) {
                        continue;
                    }
                    if cell.text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(cell.text.as_str());
                    }
                }
                line.trim_end().to_string()
            })
            .collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        for line in lines {
            println!("{line}");
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("iskra-bench: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(cmd) = cfg.exec_cmd {
        return run_external_in_iskra(cfg.cols, cfg.rows, cfg.no_shape, cfg.dump_screen, cmd);
    }

    // Before `--save`, which can name the same file, and before minutes of work.
    let baseline = match cfg.check.as_deref().map(read_baseline).transpose() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("iskra-bench: {e}");
            return ExitCode::FAILURE;
        }
    };

    let want = |name: &str| cfg.filter.as_deref().is_none_or(|sub| name.contains(sub));

    let mut results = Vec::new();
    if want("vt_write_telescope_full") {
        results.push(bench_vt_write(cfg.iters));
    }
    if want("vt_snapshot_dirty_full") {
        results.push(bench_vt_snapshot_full(cfg.iters));
    }
    if want("vt_snapshot_dirty_sparse") {
        results.push(bench_vt_snapshot_sparse(cfg.iters));
    }
    if want("vt_snapshot_osc8_hyperlinks") {
        results.push(bench_vt_snapshot_osc8(cfg.iters));
    }
    if want("ipc_wire_encode_telescope") || want("ipc_wire_decode_apply") {
        let (enc, dec) = bench_ipc_wire(cfg.iters);
        if want("ipc_wire_encode_telescope") {
            results.push(enc);
        }
        if want("ipc_wire_decode_apply") {
            results.push(dec);
        }
    }
    for reuse in [false, true] {
        let name = if reuse {
            "scroll_one_line_pipeline_reuse"
        } else {
            "scroll_one_line_pipeline_plain"
        };
        if want(name) {
            results.push(bench_scroll_one_line(cfg.iters, reuse));
        }
    }
    if want("row_shadow_sparse_update") {
        results.push(bench_row_shadow_sparse(cfg.iters));
    }
    if want("osc7502_scan_and_mark") {
        results.push(bench_osc7502_scan_and_mark(cfg.iters));
    }
    const TEXT_SHAPE_NAMES: &[&str] = &[
        "text_shape_row_cache_hit",
        "text_shape_vertical_scroll",
        "text_shape_telescope_split_scroll",
    ];
    if TEXT_SHAPE_NAMES.iter().any(|n| want(n)) {
        for r in bench_text_shaping(cfg.iters) {
            if want(&r.name) {
                results.push(r);
            }
        }
    }
    if want("kitty_retransmit_256_frame") {
        results.push(bench_kitty_retransmit(cfg.iters));
    }
    if want("kitty_idle_refresh") {
        results.push(bench_kitty_idle_refresh(cfg.iters));
    }
    if want("kitty_page_delivery_raw") {
        results.push(bench_kitty_page_delivery(cfg.iters, WireImageEncoding::Raw));
    }
    if want("kitty_page_delivery_zstd") {
        results.push(bench_kitty_page_delivery(
            cfg.iters,
            WireImageEncoding::Zstd,
        ));
    }
    if want("kitty_placeholder_refresh") {
        results.push(bench_kitty_placeholder_refresh(cfg.iters));
    }
    if want("server_e2e_frame_ack_burst") {
        results.push(bench_server_e2e(cfg.iters));
    }
    if want("server_paced_display_refresh") {
        results.push(bench_server_paced_display_refresh(cfg.iters));
    }
    if want("server_key_to_frame_single_char") {
        results.push(bench_server_key_to_frame(cfg.iters));
    }
    if want("server_scroll_line_two_viewers") || want("server_echo_after_peer_scroll") {
        let (scroll, echo) = bench_server_scroll_two_viewers(cfg.iters);
        if want("server_scroll_line_two_viewers") {
            results.push(scroll);
        }
        if want("server_echo_after_peer_scroll") {
            results.push(echo);
        }
    }
    if want("server_type_after_scroll") {
        results.push(bench_server_type_after_scroll(cfg.iters));
    }
    for pruned in [false, true] {
        let name = if pruned {
            "server_flood_parked_viewer_pruned"
        } else {
            "server_flood_parked_viewer"
        };
        if want(name) {
            results.push(bench_server_flood_parked_viewer(cfg.iters, pruned));
        }
    }

    println!(
        "{:<35} {:>6} {:>10} {:>10} {:>10} {:>10}  notes",
        "benchmark", "iters", "mean(us)", "p50(us)", "p95(us)", "p99(us)"
    );
    println!("{}", "-".repeat(106));
    for r in &results {
        println!(
            "{:<35} {:>6} {:>10.1} {:>10.1} {:>10.1} {:>10.1}  {}",
            r.name, r.iters, r.mean_us, r.p50_us, r.p95_us, r.p99_us, r.note
        );
    }

    if let Some(ref path) = cfg.save {
        let json = serialize_json(&results);
        if let Err(e) = fs::write(path, json) {
            eprintln!("iskra-bench: failed to write {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("\nSaved baseline to {}", path.display());
    }

    if let (Some(base_path), Some(baseline)) = (&cfg.check, &baseline) {
        println!(
            "\nComparison vs {} (limit +{:.1}%):",
            base_path.display(),
            cfg.max_regression_pct
        );
        let mut compared = 0usize;
        for r in &results {
            if let Some(&base_p50) = baseline.get(&r.name)
                && base_p50 > 0.0
            {
                compared += 1;
                let delta_pct = ((r.p50_us - base_p50) / base_p50) * 100.0;
                println!(
                    "  {:<35} {:>8.1}us -> {:>8.1}us ({:+.1}%)",
                    r.name, base_p50, r.p50_us, delta_pct
                );
            }
        }
        if compared == 0 {
            eprintln!(
                "iskra-bench: 0 benchmarks matched baseline {} (check --filter or baseline names)",
                base_path.display()
            );
            return ExitCode::FAILURE;
        }
        for name in not_run(&results, baseline, want) {
            println!("  {name:<35} NOT RUN: in the baseline, but has no result now");
        }
        let failures = check_regressions(&results, baseline, cfg.max_regression_pct);
        if !failures.is_empty() {
            eprintln!("\nPERFORMANCE REGRESSION DETECTED:");
            for f in failures {
                eprintln!("  - {f}");
            }
            return ExitCode::FAILURE;
        }
        println!(
            "All benchmarks within +{:.1}% regression budget.",
            cfg.max_regression_pct
        );
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_json_roundtrip_and_regression_gate() {
        let sample = vec![
            BenchResult {
                name: "vt_snapshot_dirty_full".to_string(),
                iters: 50,
                mean_us: 1200.0,
                p50_us: 1150.0,
                p95_us: 1400.0,
                p99_us: 1500.0,
                note: "60/68 rows".to_string(),
            },
            BenchResult {
                name: "ipc_wire_decode_apply".to_string(),
                iters: 50,
                mean_us: 600.0,
                p50_us: 580.0,
                p95_us: 700.0,
                p99_us: 750.0,
                note: "20KB wire".to_string(),
            },
        ];
        let json = serialize_json(&sample);
        let parsed = parse_baseline_json(&json).expect("parse json");
        assert_eq!(parsed.get("vt_snapshot_dirty_full"), Some(&1150.0));
        assert_eq!(parsed.get("ipc_wire_decode_apply"), Some(&580.0));

        assert!(check_regressions(&sample, &parsed, 15.0).is_empty());

        let rest = &sample[1..];
        assert_eq!(not_run(rest, &parsed, |_| true), ["vt_snapshot_dirty_full"]);
        assert!(not_run(rest, &parsed, |name| name.contains("ipc")).is_empty());

        let mut slower = sample.clone();
        slower[0].p50_us = 1400.0; // +21.7%
        let fails = check_regressions(&slower, &parsed, 15.0);
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("vt_snapshot_dirty_full"));
    }

    #[test]
    fn baselines_load_whatever_their_layout() {
        // One benchmark per line, as earlier versions wrote them.
        let lines = "{\n  \"benchmarks\": [\n    {\"name\": \"a \\\"b\\\"\", \"iters\": 5, \
                     \"mean_us\": 2.000, \"p50_us\": 1.500, \"p95_us\": 3.000, \"p99_us\": 4.000}\n  ]\n}\n";
        let expected = BTreeMap::from([("a \"b\"".to_string(), 1.5)]);
        assert_eq!(parse_baseline_json(lines), Ok(expected.clone()));

        let value: Value = serde_json::from_str(lines).expect("valid JSON");
        assert_eq!(
            parse_baseline_json(&value.to_string()),
            Ok(expected.clone())
        );
        assert_eq!(parse_baseline_json(&format!("{value:#}")), Ok(expected));

        assert!(parse_baseline_json("{\"benchmarks\": []}").is_err());
        assert!(parse_baseline_json("{\"benchmarks\": [{\"name\": \"a\"}]}").is_err());
    }

    #[test]
    fn summarize_computes_ordered_percentiles() {
        let r = summarize("demo", vec![50.0, 10.0, 30.0, 20.0, 40.0], String::new());
        assert!((r.mean_us - 30.0).abs() < 1e-6);
        assert!((r.p50_us - 30.0).abs() < 1e-6);
        assert!(r.p95_us >= r.p50_us);
        assert!(r.p99_us >= r.p95_us);
    }
}
