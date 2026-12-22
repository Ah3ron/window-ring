//! window-ring companion: serves the active-window shimmer as a Noctalia
//! pixelStream. Geometry and settings arrive in a small key=value state file
//! written by the plugin service; frames are rendered on REQUEST into the
//! buffer Noctalia is not displaying, so the shell paces the animation.

use std::ffi::{c_int, c_void, CString};
use std::fs;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_CLIENTS: usize = 8;
const MAX_DIM: i32 = 4096;
const MAX_PIXELS: i64 = 4194304;
const CUTOFF: f64 = 20.0;
const FLOCK_DUR: f64 = 0.52;
const GATHER_DUR: f64 = 0.38;
const OUT_DUR: f64 = 0.40;
const DEFAULT_COUNT: i32 = 620;
const PI: f64 = std::f64::consts::PI;
const IDLE_POLL_MS: c_int = 50;

const MSG_HELLO: u32 = 1;
const MSG_REQUEST: u32 = 2;
const HELLO_VERSION: u32 = 1;
const OUT_BUFFER: u32 = 1;
const OUT_FRAME: u32 = 2;

#[derive(Clone, Copy, Default, PartialEq)]
struct State {
    active: bool,
    epoch: i64,
    ax: f64,
    ay: f64,
    ox: f64,
    oy: f64,
    wx: f64,
    wy: f64,
    ww: f64,
    wh: f64,
    wasx: f64,
    wasy: f64,
    wasw: f64,
    wash: f64,
    fw: i32,
    fh: i32,
    k: f64,
    cell: f64,
    corner: f64,
    ink: [u8; 3],
    speed: f64,
    fps: f64,
    count: i32,
}

struct Buffer {
    fd: c_int,
    map: *mut u8,
    size: usize,
    w: i32,
    h: i32,
    valid: bool,
    announced: bool,
    // Painted horizontal span per row, so the next frame clears with one
    // memset per touched row instead of thousands of per-cell rectangles.
    row_lo: Vec<i32>,
    row_hi: Vec<i32>,
    dirty_rows: Vec<i32>,
}

impl Buffer {
    fn new() -> Self {
        Self {
            fd: -1,
            map: ptr::null_mut(),
            size: 0,
            w: 0,
            h: 0,
            valid: false,
            announced: false,
            row_lo: Vec::new(),
            row_hi: Vec::new(),
            dirty_rows: Vec::new(),
        }
    }

    fn release_mem(&mut self) {
        if !self.map.is_null() && self.map as *mut c_void != libc::MAP_FAILED {
            unsafe {
                libc::munmap(self.map as *mut c_void, self.size);
            }
        }
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
        self.map = ptr::null_mut();
        self.fd = -1;
        self.size = 0;
        self.w = 0;
        self.h = 0;
        self.valid = false;
        self.announced = false;
        self.row_lo.clear();
        self.row_hi.clear();
        self.dirty_rows.clear();
    }

    fn destroy(&mut self) {
        self.release_mem();
    }

    fn alloc(&mut self, w: i32, h: i32) -> bool {
        self.release_mem();
        let need = w as usize * h as usize * 4;
        let name = CString::new("window-ring").unwrap();
        let fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if fd < 0 {
            return false;
        }
        if unsafe { libc::ftruncate(fd, need as libc::off_t) } != 0 {
            unsafe {
                libc::close(fd);
            }
            return false;
        }
        let map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                need,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            unsafe {
                libc::close(fd);
            }
            return false;
        }
        // Required by the protocol; failure to seal is not fatal.
        unsafe {
            libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK);
        }
        self.fd = fd;
        self.map = map as *mut u8;
        self.size = need;
        self.w = w;
        self.h = h;
        self.valid = true;
        self.announced = false;
        self.row_lo = vec![i32::MAX; h as usize];
        self.row_hi = vec![-1; h as usize];
        self.dirty_rows.clear();
        true
    }
}

struct Client {
    fd: c_int,
    hello: bool,
    pending: bool,
    shown: c_int,
    buf: [Buffer; 2],
    next_allowed: f64,
}

impl Client {
    fn new() -> Self {
        Self {
            fd: -1,
            hello: false,
            pending: false,
            shown: -1,
            buf: [Buffer::new(), Buffer::new()],
            next_allowed: 0.0,
        }
    }

    fn close(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
        self.buf[0].destroy();
        self.buf[1].destroy();
        self.fd = -1;
        self.hello = false;
        self.pending = false;
        self.shown = -1;
        self.next_allowed = 0.0;
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn mono_now() -> f64 {
    let mut ts: libc::timespec = unsafe { mem::zeroed() };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
}

fn clampd(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

fn ramp(from: f64, to: f64, v: f64) -> f64 {
    clampd((v - from) / (to - from), 0.0, 1.0)
}

fn ease(v: f64) -> f64 {
    v * v * (3.0 - 2.0 * v)
}

/* ---- reference shader (Ring.frag) ---------------------------------------- */

fn outside_dist(px: f64, py: f64, hx: f64, hy: f64, r: f64) -> f64 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let mx = if qx > 0.0 { qx } else { 0.0 };
    let my = if qy > 0.0 { qy } else { 0.0 };
    let mut m = if qx > qy { qx } else { qy };
    if m > 0.0 {
        m = 0.0;
    }
    (mx * mx + my * my).sqrt() + m - r
}

fn along_edge(qx: f64, qy: f64, ex: f64, ey: f64) -> f64 {
    let l = qx;
    let r = ex - qx;
    let u = qy;
    let d = ey - qy;
    let mut m = l;
    if r < m {
        m = r;
    }
    if u < m {
        m = u;
    }
    if d < m {
        m = d;
    }
    let cx = clampd(qx, 0.0, ex);
    let cy = clampd(qy, 0.0, ey);
    if m == u {
        return cx;
    }
    if m == r {
        return ex + cy;
    }
    if m == d {
        return 2.0 * ex + ey - cx;
    }
    2.0 * ex + 2.0 * ey - cy
}

#[derive(Clone, Copy)]
struct Term {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    gain: f64,
}

fn shimmer(cx: f64, cy: f64, t: f64, corner: f64, term: &Term) -> f64 {
    if term.w <= 0.0 || term.h <= 0.0 {
        return 0.0;
    }
    let qx = cx - term.x;
    let qy = cy - term.y;
    let hx = term.w * 0.5;
    let hy = term.h * 0.5;
    let lim = if hx < hy { hx } else { hy };
    let r = if corner > lim { lim } else { corner };
    let d = outside_dist(qx - hx, qy - hy, hx, hy, r);
    if d < 0.0 {
        return 0.0;
    }
    let s = along_edge(qx, qy, term.w, term.h);
    let tone = 0.42 + 0.34 * (s * 0.021 - t * 1.9).sin() + 0.2 * (s * 0.057 + t * 1.1).sin();
    tone * (-d / 9.0).exp()
}

/* ---- flight animation (Flock.vert / RingState.qml) ----------------------- */

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RectD {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AnimMode {
    None,
    Flock,
    Gather,
    Out,
}

struct Anim {
    mode: AnimMode,
    start: f64,
    dur: f64,
    seed: f64,
    from: RectD,
    to: RectD,
    nearx: f64,
    neary: f64,
    far: f64,
    from_at: f64,
    to_at: f64,
    flights: Vec<Flight>,
    dirty: bool,
    count: i32,
}

impl Anim {
    fn new() -> Self {
        Self {
            mode: AnimMode::None,
            start: 0.0,
            dur: 1.0,
            seed: 0.0,
            from: RectD::default(),
            to: RectD::default(),
            nearx: 0.0,
            neary: 0.0,
            far: 1.0,
            from_at: 0.0,
            to_at: 0.0,
            flights: Vec::new(),
            dirty: true,
            count: DEFAULT_COUNT,
        }
    }
}

fn chance(bird: f64, which: f64, seed: f64) -> f64 {
    let v = (bird * 12.9898 + which * 78.233 + seed * 37.719).sin() * 43758.5453;
    v - v.floor()
}

fn edge_pt(s: f64, r: RectD, off: f64) -> (f64, f64) {
    let round_ = 2.0 * (r.w + r.h);
    if round_ <= 0.0 {
        return (r.x, r.y);
    }
    let mut s = s % round_;
    if s < 0.0 {
        s += round_;
    }
    if s < r.w {
        return (r.x + s, r.y - off);
    }
    s -= r.w;
    if s < r.h {
        return (r.x + r.w + off, r.y + s);
    }
    s -= r.h;
    if s < r.w {
        return (r.x + r.w - s, r.y + r.h + off);
    }
    (r.x - off, r.y + r.h - (s - r.w))
}

fn where_on(x: f64, y: f64, r: RectD) -> f64 {
    let qx = x - r.x;
    let qy = y - r.y;
    let m = qx.min(r.w - qx).min(qy).min(r.h - qy);
    let cx = clampd(qx, 0.0, r.w);
    let cy = clampd(qy, 0.0, r.h);
    if m == qy {
        return cx;
    }
    if m == r.w - qx {
        return r.w + cy;
    }
    if m == r.h - qy {
        return 2.0 * r.w + r.h - cx;
    }
    2.0 * r.w + 2.0 * r.h - cy
}

fn flock_geom(an: &mut Anim, a: RectD, b: RectD) {
    let bx = clampd(a.x + a.w * 0.5, b.x, b.x + b.w);
    let by = clampd(a.y + a.h * 0.5, b.y, b.y + b.h);
    let ax = clampd(bx, a.x, a.x + a.w);
    let ay = clampd(by, a.y, a.y + a.h);
    let nx = clampd(ax, b.x, b.x + b.w);
    let ny = clampd(ay, b.y, b.y + b.h);
    let sa = where_on(ax, ay, a);
    let sb = where_on(nx, ny, b);
    let ra = 2.0 * (a.w + a.h);
    let mut far = 1.0f64;
    for i in 0..64 {
        let (px, py) = edge_pt(sa + (i as f64 / 64.0 - 0.5) * ra, a, 3.5);
        let dist = (px - nx).hypot(py - ny);
        if dist > far {
            far = dist;
        }
    }
    an.from = a;
    an.to = b;
    an.from_at = sa;
    an.to_at = sb;
    an.nearx = nx;
    an.neary = ny;
    an.far = far;
}

fn anim_start_flock(an: &mut Anim, a: RectD, b: RectD, now: f64) {
    an.mode = AnimMode::Flock;
    an.start = now;
    an.dur = FLOCK_DUR;
    flock_geom(an, a, b);
    an.dirty = true;
}

fn anim_start_gather(an: &mut Anim, b: RectD, now: f64) {
    an.mode = AnimMode::Gather;
    an.start = now;
    an.dur = GATHER_DUR;
    an.from = b;
    an.to = b;
    an.from_at = 0.0;
    an.to_at = 0.0;
    an.nearx = 0.0;
    an.neary = 0.0;
    an.far = 1.0;
    an.dirty = true;
}

fn anim_start_out(an: &mut Anim, a: RectD, now: f64) {
    an.mode = AnimMode::Out;
    an.start = now;
    an.dur = OUT_DUR;
    an.from = a;
    an.to = a;
    an.from_at = 0.0;
    an.to_at = 0.0;
    an.nearx = 0.0;
    an.neary = 0.0;
    an.far = 1.0;
    an.dirty = true;
}

/* ---- buffers -------------------------------------------------------------- */

#[inline]
fn paint_rect(b: &mut Buffer, mut x0: i32, mut y0: i32, mut x1: i32, mut y1: i32, ink: u32) {
    if x0 < 0 {
        x0 = 0;
    }
    if y0 < 0 {
        y0 = 0;
    }
    if x1 > b.w {
        x1 = b.w;
    }
    if y1 > b.h {
        y1 = b.h;
    }
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let row = b.w as usize * 4;
    unsafe {
        for y in y0..y1 {
            let mut p = b.map.add(y as usize * row + x0 as usize * 4) as *mut u32;
            for _ in x0..x1 {
                *p = ink;
                p = p.add(1);
            }
            let yi = y as usize;
            if b.row_lo[yi] == i32::MAX {
                b.dirty_rows.push(y);
                b.row_lo[yi] = x0;
                b.row_hi[yi] = x1;
            } else {
                if x0 < b.row_lo[yi] {
                    b.row_lo[yi] = x0;
                }
                if x1 > b.row_hi[yi] {
                    b.row_hi[yi] = x1;
                }
            }
        }
    }
}

#[inline]
fn paint_cell(b: &mut Buffer, st: &State, gx: f64, gy: f64, ink: u32) {
    let x0 = ((gx - st.ox) * st.k + 0.5).floor() as i32;
    let x1 = ((gx + st.cell - st.ox) * st.k + 0.5).floor() as i32;
    let y0 = ((gy - st.oy) * st.k + 0.5).floor() as i32;
    let y1 = ((gy + st.cell - st.oy) * st.k + 0.5).floor() as i32;
    paint_rect(b, x0, y0, x1, y1, ink);
}

#[inline]
fn paint_grid_cell(b: &mut Buffer, st: &State, px: f64, py: f64, ink: u32) {
    let cell = st.cell;
    let gx = st.ax + ((px - st.ax) / cell).floor() * cell;
    let gy = st.ay + ((py - st.ay) / cell).floor() * cell;
    paint_cell(b, st, gx, gy, ink);
}

fn render_ring_area(
    b: &mut Buffer,
    st: &State,
    t: f64,
    terms: &[Term],
    minx: f64,
    miny: f64,
    maxx: f64,
    maxy: f64,
    ink: u32,
) {
    let ax = st.ax;
    let ay = st.ay;
    let cell = st.cell;
    let mut i0 = ((minx - ax) / cell).floor() as i64;
    let mut i1 = ((maxx - ax) / cell).floor() as i64;
    let mut j0 = ((miny - ay) / cell).floor() as i64;
    let mut j1 = ((maxy - ay) / cell).floor() as i64;

    // Restrict to the grid cells that can land inside the frame.
    let frame_x1 = st.ox + st.fw as f64 / st.k;
    let frame_y1 = st.oy + st.fh as f64 / st.k;
    let fi0 = ((st.ox - ax) / cell).floor() as i64 - 1;
    let fi1 = ((frame_x1 - ax) / cell).floor() as i64 + 1;
    let fj0 = ((st.oy - ay) / cell).floor() as i64 - 1;
    let fj1 = ((frame_y1 - ay) / cell).floor() as i64 + 1;
    if i0 < fi0 {
        i0 = fi0;
    }
    if i1 > fi1 {
        i1 = fi1;
    }
    if j0 < fj0 {
        j0 = fj0;
    }
    if j1 > fj1 {
        j1 = fj1;
    }
    if i0 > i1 || j0 > j1 {
        return;
    }

    for j in j0..=j1 {
        let cy = ay + (j as f64 + 0.5) * cell;
        for i in i0..=i1 {
            let cx = ax + (i as f64 + 0.5) * cell;
            let mut tone = 0.0;
            for term in terms {
                // The ring fades out over CUTOFF; skip the SDF/trig outside it.
                if cx < term.x - CUTOFF
                    || cx > term.x + term.w + CUTOFF
                    || cy < term.y - CUTOFF
                    || cy > term.y + term.h + CUTOFF
                {
                    continue;
                }
                tone += shimmer(cx, cy, t, st.corner, term) * term.gain;
            }
            if tone <= 0.03 {
                continue;
            }
            let phase = i as f64 * 0.7548776662 + j as f64 * 0.5698402910;
            let order = (phase - phase.floor()) * 0.94 + 0.03;
            // Square the density so dots cluster at the edge and thin out farther away.
            if tone * tone <= order {
                continue;
            }
            paint_cell(b, st, ax + i as f64 * cell, ay + j as f64 * cell, ink);
        }
    }
}

fn render_ring_terms(b: &mut Buffer, st: &State, t: f64, terms: &[Term], ink: u32) {
    let nt = terms.len();
    if nt == 0 {
        return;
    }
    if nt == 2 {
        let ax0 = terms[0].x - CUTOFF;
        let ay0 = terms[0].y - CUTOFF;
        let ax1 = terms[0].x + terms[0].w + CUTOFF;
        let ay1 = terms[0].y + terms[0].h + CUTOFF;
        let bx0 = terms[1].x - CUTOFF;
        let by0 = terms[1].y - CUTOFF;
        let bx1 = terms[1].x + terms[1].w + CUTOFF;
        let by1 = terms[1].y + terms[1].h + CUTOFF;
        if !(ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1) {
            render_ring_area(b, st, t, &terms[0..1], ax0, ay0, ax1, ay1, ink);
            render_ring_area(b, st, t, &terms[1..2], bx0, by0, bx1, by1, ink);
            return;
        }
    }
    let mut minx = 1e30;
    let mut miny = 1e30;
    let mut maxx = -1e30;
    let mut maxy = -1e30;
    for term in terms {
        if term.x - CUTOFF < minx {
            minx = term.x - CUTOFF;
        }
        if term.y - CUTOFF < miny {
            miny = term.y - CUTOFF;
        }
        if term.x + term.w + CUTOFF > maxx {
            maxx = term.x + term.w + CUTOFF;
        }
        if term.y + term.h + CUTOFF > maxy {
            maxy = term.y + term.h + CUTOFF;
        }
    }
    render_ring_area(b, st, t, terms, minx, miny, maxx, maxy, ink);
}

#[inline]
fn fly_bird(b: &mut Buffer, st: &State, fl: &Flight, f: f64, ink: u32) {
    let e = ease(f);
    let wx = fl.qx - fl.px;
    let wy = fl.qy - fl.py;
    let arc = (e * PI).sin() * fl.bend;
    let atx = fl.px + wx * e - wy * fl.ilen * arc;
    let aty = fl.py + wy * e + wx * fl.ilen * arc;
    paint_grid_cell(b, st, atx, aty, ink);
}

/// Per-bird geometry for one flight, computed once per animation (or when the
/// window geometry changes) instead of on every frame.
#[derive(Clone, Copy, Default)]
struct Flight {
    px: f64,
    py: f64,
    qx: f64,
    qy: f64,
    ilen: f64,
    bend: f64,
    own: f64,
    delay: f64,
}

impl Flight {
    fn set(&mut self, px: f64, py: f64, qx: f64, qy: f64) {
        let (wx, wy) = (qx - px, qy - py);
        let len = wx.hypot(wy);
        self.px = px;
        self.py = py;
        self.qx = qx;
        self.qy = qy;
        self.ilen = if len < 1e-6 { 1.0 } else { 1.0 / len };
    }
}

fn build_flights(an: &mut Anim) {
    an.dirty = false;
    if an.mode == AnimMode::Flock {
        let count = an.count.max(0);
        an.flights.resize(count as usize, Flight::default());
        let count = count as f64;
        for (bi, fl) in an.flights.iter_mut().enumerate() {
            let bird = bi as f64;
            let u = bird / count - 0.5;
            let (px, py) = edge_pt(
                an.from_at + u * 2.0 * (an.from.w + an.from.h),
                an.from,
                chance(bird, 1.0, an.seed) * 7.0,
            );
            let (qx, qy) = edge_pt(
                an.to_at + u * 2.0 * (an.to.w + an.to.h),
                an.to,
                chance(bird, 2.0, an.seed) * 7.0,
            );
            fl.set(px, py, qx, qy);
            fl.bend = (chance(bird, 3.0, an.seed) - 0.5) * 150.0;
            let own = chance(bird, 4.0, an.seed);
            fl.own = own;
            fl.delay = 0.5 * (px - an.nearx).hypot(py - an.neary) / an.far + own * 0.06;
        }
    } else if an.mode == AnimMode::Gather {
        let r = an.to;
        let count = an.count.max(0);
        an.flights.resize(count as usize, Flight::default());
        let count = count as f64;
        for (bi, fl) in an.flights.iter_mut().enumerate() {
            let bird = bi as f64;
            let s = bird / count * 2.0 * (r.w + r.h);
            let (px, py) = edge_pt(
                s + (chance(bird, 1.0, an.seed) - 0.5) * 200.0,
                r,
                20.0 + chance(bird, 2.0, an.seed) * 100.0,
            );
            let (qx, qy) = edge_pt(s, r, chance(bird, 3.0, an.seed) * 7.0);
            fl.set(px, py, qx, qy);
            fl.bend = (chance(bird, 4.0, an.seed) - 0.5) * 40.0;
            fl.own = chance(bird, 5.0, an.seed);
            fl.delay = chance(bird, 6.0, an.seed) * 0.3;
        }
    } else if an.mode == AnimMode::Out {
        let r = an.from;
        let count = an.count.max(0);
        an.flights.resize(count as usize, Flight::default());
        let count = count as f64;
        for (bi, fl) in an.flights.iter_mut().enumerate() {
            let bird = bi as f64;
            let s = bird / count * 2.0 * (r.w + r.h);
            let (px, py) = edge_pt(s, r, 3.5 + chance(bird, 1.0, an.seed) * 3.0);
            let (qx, qy) = edge_pt(
                s + (chance(bird, 2.0, an.seed) - 0.5) * 140.0,
                r,
                26.0 + chance(bird, 3.0, an.seed) * 100.0,
            );
            fl.set(px, py, qx, qy);
            fl.bend = (chance(bird, 4.0, an.seed) - 0.5) * 60.0;
            fl.own = chance(bird, 5.0, an.seed);
            fl.delay = fl.own * 0.15;
        }
    } else {
        an.flights.clear();
    }
}

/// Dots in flight: flock between windows, gather onto a new window, scatter
/// outward when none is left (Flock.vert + RingState.qml).
fn render_particles(b: &mut Buffer, st: &State, an: &Anim, travel: f64, ink: u32) {
    let (end_gain, span, start_vis) = match an.mode {
        AnimMode::Flock => (0.72, 0.42, Some(0.3)),
        AnimMode::Gather => (0.5, 0.5, None),
        AnimMode::Out => (1.0, 0.62, None),
        AnimMode::None => return,
    };
    let start_edge = ease(ramp(end_gain, 1.0, travel));
    let grow = ease(ramp(0.0, 0.3, travel)) * 0.55;
    for fl in &an.flights {
        let f = ramp(fl.delay, fl.delay + span, travel);
        let vis = if f <= 0.0 {
            start_vis.is_some() && fl.own <= grow
        } else if f >= 1.0 {
            end_gain < 1.0 && fl.own <= 1.0 - start_edge
        } else {
            true
        };
        if vis {
            fly_bird(b, st, fl, f, ink);
        }
    }
}

fn render_frame(b: &mut Buffer, st: &State, t: f64, an: &Anim, now: f64) {
    let row = b.w as usize * 4;
    // Clear only the row spans this buffer lit last time, one memset per row.
    for &y in &b.dirty_rows {
        let yi = y as usize;
        let x0 = b.row_lo[yi];
        let x1 = b.row_hi[yi];
        if x1 > x0 {
            unsafe {
                ptr::write_bytes(
                    b.map.add(yi * row + x0 as usize * 4),
                    0,
                    (x1 - x0) as usize * 4,
                );
            }
        }
        b.row_lo[yi] = i32::MAX;
        b.row_hi[yi] = -1;
    }
    b.dirty_rows.clear();

    let mut travel = 1.0;
    if an.mode != AnimMode::None {
        travel = clampd((now - an.start) / an.dur, 0.0, 1.0);
    }

    let zero = Term {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
        gain: 0.0,
    };
    let mut terms = [zero; 2];
    let mut nt = 0usize;
    let mut push = |x: f64, y: f64, w: f64, h: f64, gain: f64| {
        if nt < terms.len() && w > 0.0 && h > 0.0 && gain > 0.0005 {
            terms[nt] = Term { x, y, w, h, gain };
            nt += 1;
        }
    };
    match an.mode {
        AnimMode::Flock => {
            let wg = 1.0 - ease(ramp(0.0, 0.3, travel));
            let ng = ease(ramp(0.72, 1.0, travel));
            push(st.wasx, st.wasy, st.wasw, st.wash, wg);
            push(st.wx, st.wy, st.ww, st.wh, ng);
        }
        AnimMode::Gather => {
            let ng = ease(ramp(0.5, 1.0, travel));
            push(st.wx, st.wy, st.ww, st.wh, ng);
        }
        AnimMode::Out => {
            let wg = 1.0 - ease(ramp(0.0, 0.7, travel));
            push(st.wasx, st.wasy, st.wasw, st.wash, wg);
        }
        AnimMode::None => {
            push(st.wx, st.wy, st.ww, st.wh, 1.0);
        }
    }

    let ink =
        st.ink[0] as u32 | ((st.ink[1] as u32) << 8) | ((st.ink[2] as u32) << 16) | 0xFF000000;
    render_ring_terms(b, st, t, &terms[..nt], ink);
    if an.mode != AnimMode::None && travel < 1.0 {
        render_particles(b, st, an, travel, ink);
    }
}

/* ---- state file ----------------------------------------------------------- */

fn parse_num(v: &str, out: &mut f64) -> bool {
    if v.is_empty() {
        return false;
    }
    match v.parse::<f64>() {
        Ok(d) if d.is_finite() => {
            *out = d;
            true
        }
        _ => false,
    }
}

const R_AX: u32 = 1 << 0;
const R_AY: u32 = 1 << 1;
const R_OX: u32 = 1 << 2;
const R_OY: u32 = 1 << 3;
const R_WX: u32 = 1 << 4;
const R_WY: u32 = 1 << 5;
const R_WW: u32 = 1 << 6;
const R_WH: u32 = 1 << 7;
const R_WASX: u32 = 1 << 8;
const R_WASY: u32 = 1 << 9;
const R_WASW: u32 = 1 << 10;
const R_WASH: u32 = 1 << 11;
const R_FW: u32 = 1 << 12;
const R_FH: u32 = 1 << 13;
const R_K: u32 = 1 << 14;
const R_CELL: u32 = 1 << 15;
const R_CORNER: u32 = 1 << 16;
const R_INK: u32 = 1 << 17;
const R_SPEED: u32 = 1 << 18;
const R_FPS: u32 = 1 << 19;
const R_COUNT: u32 = 1 << 20;
const R_ALL: u32 = (1 << 21) - 1;

fn trim(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t' || c == '\r' || c == '\n')
}

fn parse_state(text: &str) -> Option<State> {
    let mut s = State::default();
    let mut have_active = false;
    let mut have_epoch = false;
    let mut seen: u32 = 0;
    let mut d = 0.0;

    for line in text.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = trim(key);
        let val = trim(val);
        match key {
            "active" => {
                if !parse_num(val, &mut d) || (d != 0.0 && d != 1.0) {
                    return None;
                }
                s.active = d != 0.0;
                have_active = true;
            }
            "epoch" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.epoch = d as i64;
                have_epoch = true;
            }
            "ax" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.ax = d;
                seen |= R_AX;
            }
            "ay" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.ay = d;
                seen |= R_AY;
            }
            "ox" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.ox = d;
                seen |= R_OX;
            }
            "oy" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.oy = d;
                seen |= R_OY;
            }
            "wx" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wx = d;
                seen |= R_WX;
            }
            "wy" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wy = d;
                seen |= R_WY;
            }
            "ww" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.ww = d;
                seen |= R_WW;
            }
            "wh" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wh = d;
                seen |= R_WH;
            }
            "wasx" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wasx = d;
                seen |= R_WASX;
            }
            "wasy" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wasy = d;
                seen |= R_WASY;
            }
            "wasw" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wasw = d;
                seen |= R_WASW;
            }
            "wash" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.wash = d;
                seen |= R_WASH;
            }
            "fw" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.fw = d as i32;
                seen |= R_FW;
            }
            "fh" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.fh = d as i32;
                seen |= R_FH;
            }
            "k" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.k = d;
                seen |= R_K;
            }
            "cell" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.cell = d;
                seen |= R_CELL;
            }
            "corner" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.corner = d;
                seen |= R_CORNER;
            }
            "speed" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.speed = d;
                seen |= R_SPEED;
            }
            "fps" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.fps = d;
                seen |= R_FPS;
            }
            "count" => {
                if !parse_num(val, &mut d) {
                    return None;
                }
                s.count = d as i32;
                seen |= R_COUNT;
            }
            "ink" => {
                let bytes = val.as_bytes();
                if bytes.len() != 7 || bytes[0] != b'#' {
                    return None;
                }
                let mut ink = [0u8; 3];
                for i in 0..3 {
                    let part = val.get(1 + i * 2..3 + i * 2)?;
                    match u8::from_str_radix(part, 16) {
                        Ok(v) => ink[i] = v,
                        Err(_) => return None,
                    }
                }
                s.ink = ink;
                seen |= R_INK;
            }
            _ => {}
        }
    }

    if !have_active || !have_epoch {
        return None;
    }
    if !s.active {
        s.ww = 0.0;
        s.wh = 0.0;
        return Some(s);
    }
    if seen != R_ALL
        || s.fw < 1
        || s.fh < 1
        || s.fw > MAX_DIM
        || s.fh > MAX_DIM
        || s.fw as i64 * s.fh as i64 > MAX_PIXELS
        || s.k <= 0.0
        || s.cell < 0.5
        || s.cell > 64.0
        || s.corner < 0.0
        || s.speed < 0.0
        || s.fps < 1.0
        || s.fps > 240.0
        || s.count < 0
        || s.count > 2000
        || s.ww < 0.0
        || s.wh < 0.0
        || ((s.ww == 0.0) != (s.wh == 0.0))
    {
        return None;
    }
    Some(s)
}

fn rect_of(s: &State) -> Option<RectD> {
    if !s.active || s.ww <= 0.0 || s.wh <= 0.0 {
        return None;
    }
    Some(RectD {
        x: s.wx,
        y: s.wy,
        w: s.ww,
        h: s.wh,
    })
}

fn rect_of_was(s: &State) -> Option<RectD> {
    if s.wasw <= 0.0 || s.wash <= 0.0 {
        return None;
    }
    Some(RectD {
        x: s.wasx,
        y: s.wasy,
        w: s.wasw,
        h: s.wash,
    })
}

/// Keep a running flight aimed at the window's latest geometry. Hyprland can
/// move the focused window after the focus event (scrolling/tiling layout), so
/// the destination from the first state snapshot is not necessarily final.
fn refresh_anim_geom(an: &mut Anim, st: &State) {
    match an.mode {
        AnimMode::Flock => {
            if let (Some(a), Some(b)) = (rect_of_was(st), rect_of(st)) {
                if a != an.from || b != an.to {
                    flock_geom(an, a, b);
                    an.dirty = true;
                }
            }
        }
        AnimMode::Gather => {
            if let Some(b) = rect_of(st) {
                if b != an.to {
                    an.from = b;
                    an.to = b;
                    an.dirty = true;
                }
            }
        }
        AnimMode::Out => {
            if let Some(a) = rect_of_was(st) {
                if a != an.from {
                    an.from = a;
                    an.to = a;
                    an.dirty = true;
                }
            }
        }
        AnimMode::None => {}
    }
}

fn poll_state(path: &str, st: &mut State, initialized: &mut bool, an: &mut Anim, now: f64) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return,
    };
    if text.is_empty() || text.len() >= 2048 {
        return;
    }
    let ns = match parse_state(&text) {
        Some(ns) => ns,
        None => return,
    };

    if !*initialized {
        an.mode = AnimMode::None;
        if let Some(b) = rect_of(&ns) {
            anim_start_gather(an, b, now);
        }
    } else if ns.epoch != st.epoch && ns.active {
        an.seed += 0.731;
        let a = rect_of(st);
        let b = rect_of(&ns);
        match (a, b) {
            (Some(a), Some(b)) => anim_start_flock(an, a, b, now),
            (None, Some(b)) => anim_start_gather(an, b, now),
            _ => {
                if let Some(a) = a.or_else(|| rect_of_was(&ns)) {
                    anim_start_out(an, a, now);
                } else {
                    an.mode = AnimMode::None;
                }
            }
        }
    } else if ns.active && !st.active && ns.epoch == st.epoch {
        an.seed += 0.731;
        if let Some(b) = rect_of(&ns) {
            anim_start_gather(an, b, now);
        } else {
            an.mode = AnimMode::None;
        }
    }
    if !ns.active {
        an.mode = AnimMode::None;
    }
    *st = ns;
    *initialized = true;
    refresh_anim_geom(an, st);
}

/* ---- pixel stream protocol ------------------------------------------------ */

fn send_buffer_msg(c: &mut Client, id: i32, w: i32, h: i32, memfd: c_int) -> bool {
    let mut msg: [u32; 4] = [OUT_BUFFER, id as u32, w as u32, h as u32];
    let mut iov = libc::iovec {
        iov_base: msg.as_mut_ptr() as *mut c_void,
        iov_len: msg.len() * mem::size_of::<u32>(),
    };
    let mut cbuf = [0u64; 8];
    let mut mh: libc::msghdr = unsafe { mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.as_mut_ptr() as *mut c_void;
    mh.msg_controllen = unsafe { libc::CMSG_SPACE(mem::size_of::<c_int>() as u32) as _ };
    unsafe {
        let cm = libc::CMSG_FIRSTHDR(&mh);
        if cm.is_null() {
            return false;
        }
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN(mem::size_of::<c_int>() as u32) as _;
        ptr::copy_nonoverlapping(
            &memfd as *const c_int as *const u8,
            libc::CMSG_DATA(cm),
            mem::size_of::<c_int>(),
        );
        libc::sendmsg(c.fd, &mh, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
            == (msg.len() * mem::size_of::<u32>()) as isize
    }
}

fn send_frame_msg(c: &mut Client, id: i32) -> bool {
    let msg: [u32; 2] = [OUT_FRAME, id as u32];
    unsafe {
        libc::send(
            c.fd,
            msg.as_ptr() as *const c_void,
            msg.len() * mem::size_of::<u32>(),
            libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
        ) == (msg.len() * mem::size_of::<u32>()) as isize
    }
}

/// Reads and validates all queued messages; returns false when the peer must
/// be closed (EOF, malformed or out-of-order message).
fn client_read_messages(c: &mut Client) -> bool {
    loop {
        let mut words = [0u32; 16];
        let mut cbuf = [0u64; 16];
        let mut iov = libc::iovec {
            iov_base: words.as_mut_ptr() as *mut c_void,
            iov_len: mem::size_of_val(&words),
        };
        let mut mh: libc::msghdr = unsafe { mem::zeroed() };
        mh.msg_iov = &mut iov;
        mh.msg_iovlen = 1;
        mh.msg_control = cbuf.as_mut_ptr() as *mut c_void;
        mh.msg_controllen = cbuf.len() * mem::size_of::<u64>();
        let n =
            unsafe { libc::recvmsg(c.fd, &mut mh, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                return true;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        unsafe {
            let mut cm = libc::CMSG_FIRSTHDR(&mh);
            while !cm.is_null() {
                if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*cm).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                        / mem::size_of::<c_int>();
                    let data = libc::CMSG_DATA(cm);
                    for i in 0..count {
                        let mut fd: c_int = 0;
                        ptr::copy_nonoverlapping(
                            data.add(i * mem::size_of::<c_int>()),
                            &mut fd as *mut c_int as *mut u8,
                            mem::size_of::<c_int>(),
                        );
                        libc::close(fd);
                    }
                }
                cm = libc::CMSG_NXTHDR(&mh, cm);
            }
        }
        if (mh.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC)) != 0 {
            return false;
        }
        if n % 4 != 0 {
            return false;
        }
        let count = n as usize / 4;
        if !c.hello {
            if count != 2 || words[0] != MSG_HELLO || words[1] != HELLO_VERSION {
                return false;
            }
            c.hello = true;
        } else {
            if count != 2 || words[0] != MSG_REQUEST || words[1] != 0 || c.pending {
                return false;
            }
            c.pending = true;
        }
    }
}

fn client_service(c: &mut Client, st: &State, t: f64, an: &Anim, now: f64) {
    if !c.hello || !c.pending || !st.active {
        return;
    }
    if st.fw < 1 || st.fh < 1 || st.k <= 0.0 {
        return;
    }
    if now < c.next_allowed {
        return;
    }
    let id = if c.shown >= 0 { 1 - c.shown } else { 0 };
    let bid = id as usize;
    if !c.buf[bid].valid || c.buf[bid].w != st.fw || c.buf[bid].h != st.fh {
        if !c.buf[bid].alloc(st.fw, st.fh) {
            c.close();
            return;
        }
    }
    render_frame(&mut c.buf[bid], st, t, an, now);
    if !c.buf[bid].announced {
        let fd = c.buf[bid].fd;
        let bw = c.buf[bid].w;
        let bh = c.buf[bid].h;
        if !send_buffer_msg(c, id, bw, bh, fd) {
            c.close();
            return;
        }
        c.buf[bid].announced = true;
    }
    if !send_frame_msg(c, id) {
        c.close();
        return;
    }
    c.shown = id as c_int;
    c.pending = false;
    c.next_allowed = now + 1.0 / clampd(st.fps, 1.0, 240.0);
}

fn client_wait_ms(c: &Client, frame_ready: bool) -> Option<c_int> {
    if !c.hello || !c.pending || !frame_ready {
        return None;
    }
    let wait = c.next_allowed - mono_now();
    if wait <= 0.0 {
        return Some(0);
    }
    Some((wait * 1000.0).ceil() as c_int)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut sock_path: Option<String> = None;
    let mut state_path: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--socket" && i + 1 < args.len() {
            i += 1;
            sock_path = Some(args[i].clone());
        } else if args[i] == "--state" && i + 1 < args.len() {
            i += 1;
            state_path = Some(args[i].clone());
        } else {
            eprintln!("usage: {} --socket PATH --state PATH", args[0]);
            std::process::exit(2);
        }
        i += 1;
    }
    let (Some(sock_path), Some(state_path)) = (sock_path, state_path) else {
        eprintln!("usage: {} --socket PATH --state PATH", args[0]);
        std::process::exit(2);
    };

    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    let lfd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if lfd < 0 {
        println!("socket: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    let sock_c = match CString::new(sock_path.as_str()) {
        Ok(c) => c,
        Err(_) => {
            println!("socket path too long: {}", sock_path);
            unsafe { libc::close(lfd) };
            std::process::exit(1);
        }
    };
    if sock_c.as_bytes().len() >= 108 {
        println!("socket path too long: {}", sock_path);
        unsafe { libc::close(lfd) };
        std::process::exit(1);
    }
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        ptr::copy_nonoverlapping(
            sock_c.as_bytes().as_ptr(),
            addr.sun_path.as_mut_ptr() as *mut u8,
            sock_c.as_bytes().len(),
        );
        libc::unlink(sock_c.as_ptr());
        if libc::bind(
            lfd,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        ) != 0
        {
            println!("bind {}: {}", sock_path, std::io::Error::last_os_error());
            libc::close(lfd);
            std::process::exit(1);
        }
        libc::chmod(sock_c.as_ptr(), 0o600);
        if libc::listen(lfd, MAX_CLIENTS as c_int) != 0 {
            println!("listen {}: {}", sock_path, std::io::Error::last_os_error());
            libc::close(lfd);
            libc::unlink(sock_c.as_ptr());
            std::process::exit(1);
        }
    }

    let mut clients: Vec<Client> = (0..MAX_CLIENTS).map(|_| Client::new()).collect();
    let mut st = State::default();
    let mut initialized = false;
    let mut an = Anim::new();
    let mut shader_time = 0.0f64;
    let mut last_iter = mono_now();
    println!("listening on {}", sock_path);

    while !STOP.load(Ordering::Relaxed) {
        let now = mono_now();
        let mut dt = now - last_iter;
        last_iter = now;
        if dt < 0.0 {
            dt = 0.0;
        }
        if dt > 0.1 {
            dt = 0.1;
        }

        poll_state(&state_path, &mut st, &mut initialized, &mut an, now);
        if an.mode != AnimMode::None && now >= an.start + an.dur {
            an.mode = AnimMode::None;
            an.dirty = true;
        }
        if an.count != st.count {
            an.count = st.count;
            an.dirty = true;
        }
        if an.dirty {
            build_flights(&mut an);
        }
        if st.active {
            shader_time += dt * st.speed;
        }

        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(1 + MAX_CLIENTS);
        let mut map: Vec<usize> = Vec::with_capacity(MAX_CLIENTS);
        pfds.push(libc::pollfd {
            fd: lfd,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut timeout = IDLE_POLL_MS;
        let frame_ready = initialized && st.active && st.fw >= 1 && st.fh >= 1 && st.k > 0.0;
        for (idx, c) in clients.iter().enumerate() {
            if c.fd < 0 {
                continue;
            }
            pfds.push(libc::pollfd {
                fd: c.fd,
                events: libc::POLLIN,
                revents: 0,
            });
            map.push(idx);
            if let Some(wait) = client_wait_ms(c, frame_ready) {
                if wait >= 0 && wait < timeout {
                    timeout = wait;
                }
            }
        }

        let nf = pfds.len();
        let pr = unsafe { libc::poll(pfds.as_mut_ptr(), nf as libc::nfds_t, timeout) };
        if pr < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != libc::EINTR {
                println!("poll: {}", std::io::Error::from_raw_os_error(err));
                break;
            }
        } else if pr > 0 {
            if (pfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    let cfd = unsafe {
                        libc::accept4(
                            lfd,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                        )
                    };
                    if cfd < 0 {
                        break;
                    }
                    let slot = clients.iter_mut().find(|c| c.fd < 0);
                    match slot {
                        Some(c) => {
                            c.fd = cfd;
                            c.shown = -1;
                        }
                        None => unsafe {
                            libc::close(cfd);
                        },
                    }
                }
            }
            for p in 1..nf {
                if pfds[p].revents == 0 {
                    continue;
                }
                let ci = map[p - 1];
                if clients[ci].fd < 0 {
                    continue;
                }
                if (pfds[p].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
                    && !client_read_messages(&mut clients[ci])
                {
                    clients[ci].close();
                }
            }
        }

        let srv_now = mono_now();
        for c in clients.iter_mut() {
            if c.fd >= 0 {
                client_service(c, &st, shader_time, &an, srv_now);
            }
        }
    }

    for c in clients.iter_mut() {
        c.close();
    }
    unsafe {
        libc::close(lfd);
        libc::unlink(sock_c.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &str = "active=1\nepoch=1\nax=0\nay=0\nox=0\noy=0\nfw=800\nfh=600\nk=1\ncell=3\ncorner=10\nink=#FFFFFF\nspeed=1\nfps=60\ncount=620\n";

    fn state_with(
        epoch: i64,
        win: Option<(f64, f64, f64, f64)>,
        was: Option<(f64, f64, f64, f64)>,
    ) -> String {
        let mut s = format!("active=1\nepoch={}\nax=0\nay=0\nox=0\noy=0\nk=1\ncell=3\ncorner=10\nink=#FFFFFF\nspeed=1\nfps=60\ncount=620\n", epoch);
        let (wx, wy, ww, wh) = win.unwrap_or((0.0, 0.0, 0.0, 0.0));
        let (x, y, w, h) = was.unwrap_or((0.0, 0.0, 0.0, 0.0));
        s.push_str(&format!(
            "wx={}\nwy={}\nww={}\nwh={}\nwasx={}\nwasy={}\nwasw={}\nwash={}\nfw=800\nfh=600\n",
            wx, wy, ww, wh, x, y, w, h
        ));
        s
    }

    fn poll(path: &str, st: &mut State, init: &mut bool, an: &mut Anim, text: &str, now: f64) {
        fs::write(path, text).unwrap();
        poll_state(path, st, init, an, now);
    }

    #[test]
    fn retargets_flight_on_same_epoch_geometry() {
        let path = std::env::temp_dir().join(format!("window-ring-state-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let a = (100.0, 100.0, 300.0, 200.0);
        let b = (700.0, 500.0, 400.0, 250.0);
        let c = (900.0, 200.0, 400.0, 250.0);
        let mut st = State::default();
        let mut init = false;
        let mut an = Anim::new();
        poll(path, &mut st, &mut init, &mut an, &KEYS, 0.0);
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(1, Some(a), None),
            0.1,
        );
        assert_eq!(an.mode, AnimMode::Gather);
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(2, Some(b), Some(a)),
            0.2,
        );
        assert_eq!(an.mode, AnimMode::Flock);
        assert_eq!(
            an.to,
            RectD {
                x: b.0,
                y: b.1,
                w: b.2,
                h: b.3
            }
        );
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(2, Some(c), Some(a)),
            0.3,
        );
        assert_eq!(an.mode, AnimMode::Flock);
        assert_eq!(
            an.from,
            RectD {
                x: a.0,
                y: a.1,
                w: a.2,
                h: a.3
            }
        );
        assert_eq!(
            an.to,
            RectD {
                x: c.0,
                y: c.1,
                w: c.2,
                h: c.3
            }
        );
        assert_eq!(an.nearx, 900.0);
        assert_eq!(an.neary, 200.0);

        // Gather after inactivity follows geometry updates within one epoch.
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            "active=0\nepoch=3\n",
            0.4,
        );
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(4, Some(b), None),
            0.5,
        );
        assert_eq!(an.mode, AnimMode::Gather);
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(4, Some(c), None),
            0.6,
        );
        assert_eq!(an.mode, AnimMode::Gather);
        assert_eq!(
            an.from,
            RectD {
                x: c.0,
                y: c.1,
                w: c.2,
                h: c.3
            }
        );

        // Out (no window left) follows the closed window's last rect.
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(5, None, Some(a)),
            0.7,
        );
        assert_eq!(an.mode, AnimMode::Out);
        assert_eq!(
            an.from,
            RectD {
                x: a.0,
                y: a.1,
                w: a.2,
                h: a.3
            }
        );
        poll(
            path,
            &mut st,
            &mut init,
            &mut an,
            &state_with(5, None, Some(b)),
            0.8,
        );
        assert_eq!(an.mode, AnimMode::Out);
        assert_eq!(
            an.from,
            RectD {
                x: b.0,
                y: b.1,
                w: b.2,
                h: b.3
            }
        );
        let _ = fs::remove_file(path);
    }
}
