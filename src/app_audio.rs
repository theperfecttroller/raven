//! One audio track per app.
//!
//! Windows can record one app's process tree, or everything except one tree,
//! but not "everything except Discord and Spotify". So Raven records
//! everything (minus Raven itself) plus each app on its own, and makes
//! "System, minus the apps" by subtracting the apps' recordings from the
//! everything one. A launcher's own sound is its tree minus the apps it
//! started (Spotify started from a launcher is inside the launcher's tree).
//! Windows doesn't always put everything a launcher started in its tree (a
//! game Steam started, when Steam was started from another launcher, wasn't),
//! so the mixer checks with the sound itself which recording holds which app.
//!
//! Subtracting only works sample-exact, and the recordings don't line up by
//! themselves: Windows' timestamps are a counter that starts at a different
//! point for every recording (off by up to ~50 ms), and it jumps when a
//! recording skips. So the mixer finds each app's offset by matching its
//! sound against the everything recording, again after every skip, and
//! checks that subtracting really cancels it before doing it. Everything goes
//! out `DELAY` late, which leaves time to look at a new sound before it has to
//! be subtracted; the recorder shifts the video and microphone to match.
//!
//! [`Mixer`] is that maths (no Windows calls, tested below); [`open`] runs it
//! on live captures and feeds the results to the recorder as [`Source`]s.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::audio::{Source, SourceKind};
use crate::proc_audio::{self, CHANNELS, Client, DISCONTINUITY, Packet, RATE};

const SECOND: i64 = RATE as i64;
/// How late the tracks go out.
pub const DELAY: Duration = Duration::from_millis(400);
const DELAY_FRAMES: i64 = SECOND * 4 / 10;
/// The largest offset searched for between two recordings.
const MAX_LAG: i64 = SECOND / 10;
/// How much of a sound is matched to find its offset.
const WINDOW: i64 = 8192;
const MIN_WINDOW: i64 = 1024;
/// Quieter than this counts as silence (about -80 dB).
const AUDIBLE: f32 = 1e-4;
/// History kept behind the output.
const KEEP: i64 = SECOND;
/// Timestamps tick exactly one packet at a time; more than this off is a skip.
const STAMP_SLACK: i64 = 2;
/// Which recording holds which app is measured this many frames at a time.
const CHUNK: i64 = SECOND / 100;
/// How much of an app's own sound (in frames, recent counting most) has to
/// be compared before deciding that a recording doesn't hold it.
const EVIDENCE: f64 = (SECOND / 20) as f64;
/// Per chunk, how much earlier evidence still counts.
const FADE: f64 = 0.98;

pub type AppId = u32;

/// Samples placed on a timeline of frames (one per 1/48000 s).
#[derive(Default)]
struct Tape {
    base: i64,
    frames: VecDeque<Option<[f32; 2]>>,
    /// Where the next packet goes if the recording didn't skip.
    next: Option<i64>,
    /// Added to timestamps, after one went back in time.
    correction: i64,
}

impl Tape {
    fn head(&self) -> i64 {
        self.base + self.frames.len() as i64
    }

    fn get(&self, f: i64) -> Option<[f32; 2]> {
        if f < self.base {
            return None;
        }
        self.frames.get((f - self.base) as usize).copied().flatten()
    }

    fn mono(&self, f: i64) -> f32 {
        self.get(f).map_or(0.0, |s| s[0] + s[1])
    }

    /// Place a packet stamped at frame `stamp`. Packets follow each other
    /// back to back; the stamp only counts after a skip. Returns where it
    /// went and whether that was after a skip (or is the first packet).
    fn place(&mut self, stamp: i64, flags: u32, samples: &[f32]) -> (i64, bool) {
        let stamp = stamp + self.correction;
        let at = match self.next {
            Some(n) if flags & DISCONTINUITY == 0 && (stamp - n).abs() <= STAMP_SLACK => n,
            // Back in time: carry on after what's there (the offset gets
            // matched again anyway), and from then on.
            Some(n) if stamp < n => {
                self.correction += n - stamp;
                n
            }
            _ => stamp,
        };
        let skipped = self.next != Some(at) || stamp < at - STAMP_SLACK;
        let n = samples.len() / CHANNELS as usize;
        if self.frames.is_empty() || at > self.head() + 10 * SECOND || at < self.base {
            self.frames.clear();
            self.base = at;
        }
        let end = at + n as i64;
        while self.head() < end {
            self.frames.push_back(None);
        }
        for i in 0..n {
            let f = at + i as i64;
            if f >= self.base {
                self.frames[(f - self.base) as usize] = Some([samples[2 * i], samples[2 * i + 1]]);
            }
        }
        self.next = Some(end);
        (at, skipped)
    }

    fn trim(&mut self, before: i64) {
        while self.base < before && self.frames.pop_front().is_some() {
            self.base += 1;
        }
    }
}

/// A stretch of an app's recording with one offset: its frame `a` is frame
/// `a + lag` of the everything recording.
struct Seg {
    from: i64,
    lag: Option<i64>,
    /// Matching has been tried (or there was nothing to hear) up to here.
    searched_to: i64,
    /// With the offset known: new sounds up to here were checked against it.
    checked_to: i64,
    /// For a stretch that starts where the everything recording skipped: that
    /// frame of it. Where the stretch starts in the app's recording depends
    /// on the new offset, so `from` moves once that is known.
    all_from: Option<i64>,
}

/// How much of an app's own sound an ancestor's recording holds: the
/// projection `dot / own` is about 1 if it does, about 0 if not.
#[derive(Default, Clone, Copy)]
struct Inside {
    dot: f64,
    own: f64,
    frames: f64,
}

struct App {
    tape: Tape,
    segs: Vec<Seg>,
    /// Apps whose tree holds this one by the process tree, nearest first.
    ancestors: Vec<AppId>,
    /// What the sound says about each ancestor's recording holding this app.
    inside: HashMap<AppId, Inside>,
    /// Which output it goes to; only apps with one are subtracted.
    out: Option<usize>,
    /// Everything-recording frame (roughly) of the last audible sample.
    heard_at: Option<i64>,
}

impl App {
    /// This app's sample at everything-frame `x`, and whether its offset
    /// there is known (if not, it's placed by its timestamp).
    fn aligned(&self, x: i64) -> ([f32; 2], bool) {
        for (i, s) in self.segs.iter().enumerate().rev() {
            if let Some(lag) = s.lag {
                let a = x - lag;
                let end = self.segs.get(i + 1).map_or(i64::MAX, |n| n.from);
                if a >= s.from && a < end {
                    return (self.tape.get(a).unwrap_or_default(), true);
                }
            }
        }
        (self.tape.get(x).unwrap_or_default(), false)
    }

    fn latest_lag(&self) -> Option<i64> {
        self.segs.iter().rev().find_map(|s| s.lag)
    }

    /// Whether ancestor `a`'s recording holds this app: yes, unless its
    /// sound clearly isn't in there.
    fn in_tree_of(&self, a: AppId) -> bool {
        self.inside.get(&a).is_none_or(app_holds)
    }
}

/// The apps with an output, deepest in the process tree first, so an app's
/// own sound is known before it's taken out of the recordings that hold it.
struct Order<'m> {
    ids: Vec<AppId>,
    apps: Vec<&'m App>,
    /// Per app: its ancestors among these (indices).
    anc: Vec<Vec<usize>>,
    /// Per app: the ancestors whose recording holds it.
    holders: Vec<Vec<usize>>,
}

impl<'m> Order<'m> {
    fn new(apps: &'m BTreeMap<AppId, App>) -> Self {
        let mut ids: Vec<AppId> = apps.iter().filter(|(_, a)| a.out.is_some()).map(|(id, _)| *id).collect();
        ids.sort_by_key(|id| std::cmp::Reverse(apps[id].ancestors.len()));
        let list: Vec<&App> = ids.iter().map(|id| &apps[id]).collect();
        let anc: Vec<Vec<usize>> =
            list.iter().map(|a| a.ancestors.iter().filter_map(|id| ids.iter().position(|x| x == id)).collect()).collect();
        let holders = (0..list.len()).map(|i| anc[i].iter().copied().filter(|&j| list[i].in_tree_of(ids[j])).collect()).collect();
        Self { ids, apps: list, anc, holders }
    }

    /// Each app's sample at everything-frame `x`, whether it's lined up, and
    /// its own sound (its recording minus the apps that recording holds).
    fn at(&self, x: i64, vals: &mut [[f32; 2]], known: &mut [bool], own: &mut [[f32; 2]]) {
        for (i, a) in self.apps.iter().enumerate() {
            (vals[i], known[i]) = a.aligned(x);
            own[i] = vals[i];
        }
        for i in 0..self.apps.len() {
            if !known[i] {
                continue; // not lined up: stays in whatever holds it
            }
            for &j in &self.holders[i] {
                if known[j] {
                    own[j][0] -= own[i][0];
                    own[j][1] -= own[i][1];
                }
            }
        }
    }
}

/// One stretch of output, starting at everything-frame `start`: `system` is
/// everything minus the apps with an output, `outs` each output's app on its
/// own. Interleaved stereo.
pub struct Block {
    #[cfg_attr(not(test), allow(dead_code))]
    pub start: i64,
    pub system: Vec<f32>,
    pub outs: Vec<Vec<f32>>,
}

pub struct Mixer {
    /// Timestamp of the everything recording's first packet: frame 0.
    t0: Option<u64>,
    all: Tape,
    apps: BTreeMap<AppId, App>,
    /// The next frame to output.
    out_at: Option<i64>,
    /// Which recording holds which app is measured up to here.
    measured_to: Option<i64>,
    outputs: usize,
}

impl Mixer {
    pub fn new(outputs: usize) -> Self {
        Self { t0: None, all: Tape::default(), apps: BTreeMap::new(), out_at: None, measured_to: None, outputs }
    }

    fn stamp(&self, qpc: u64) -> Option<i64> {
        let t0 = self.t0?;
        Some(((qpc as i128 - t0 as i128) * RATE as i128 / 10_000_000) as i64)
    }

    pub fn add_app(&mut self, id: AppId) {
        self.apps.entry(id).or_insert(App { tape: Tape::default(), segs: Vec::new(), ancestors: Vec::new(), inside: HashMap::new(), out: None, heard_at: None });
    }

    pub fn remove_app(&mut self, id: AppId) {
        self.apps.remove(&id);
    }

    pub fn set_ancestors(&mut self, id: AppId, ancestors: Vec<AppId>) {
        if let Some(a) = self.apps.get_mut(&id) {
            a.inside.retain(|k, _| ancestors.contains(k));
            a.ancestors = ancestors;
        }
    }

    pub fn set_output(&mut self, id: AppId, out: Option<usize>) {
        if let Some(a) = self.apps.get_mut(&id) {
            a.out = out;
        }
    }

    /// Whether the app made a sound within the last `frames` (that wasn't
    /// an app it started, playing at the same time).
    pub fn heard(&self, id: AppId, frames: i64) -> bool {
        let since = self.all.head() - frames;
        let heard = |a: &App, since: i64| a.heard_at.is_some_and(|h| h >= since);
        self.apps.get(&id).is_some_and(|a| heard(a, since))
            && !self.apps.values().any(|d| d.ancestors.contains(&id) && d.in_tree_of(id) && heard(d, since - MAX_LAG))
    }

    pub fn push_all(&mut self, p: &Packet) {
        if self.t0.is_none() {
            self.t0 = Some(p.qpc);
        }
        let Some(stamp) = self.stamp(p.qpc) else { return };
        let first = self.all.next.is_none();
        let (at, skipped) = self.all.place(stamp, p.flags, &p.samples);
        if skipped && !first {
            // Every app's offset may have changed from here on.
            for app in self.apps.values_mut() {
                let a = at - app.latest_lag().unwrap_or(0);
                match app.segs.last_mut() {
                    Some(last) if a > last.from => app.segs.push(Seg { from: a, lag: None, searched_to: a, checked_to: a, all_from: Some(at) }),
                    Some(last) => last.lag = None,
                    None => {}
                }
            }
        }
    }

    pub fn push_app(&mut self, id: AppId, p: &Packet) {
        let Some(stamp) = self.stamp(p.qpc) else { return };
        let Some(app) = self.apps.get_mut(&id) else { return };
        let (at, skipped) = app.tape.place(stamp, p.flags, &p.samples);
        if skipped {
            app.segs.retain(|s| s.from < at);
            app.segs.push(Seg { from: at, lag: None, searched_to: at, checked_to: at, all_from: None });
        }
        if p.samples.iter().any(|x| x.abs() > AUDIBLE) {
            app.heard_at = Some(at + (p.samples.len() / CHANNELS as usize) as i64);
        }
    }

    /// Output everything that is `DELAY` old by now.
    pub fn process(&mut self) -> Option<Block> {
        if self.all.frames.is_empty() {
            return None;
        }
        let head = self.all.head();
        let target = head - DELAY_FRAMES;
        let from = match self.out_at {
            // After a stall, don't try to catch up on more than a second.
            Some(f) => f.max(target - SECOND),
            None => {
                self.out_at = Some(target);
                return None;
            }
        };
        if target <= from {
            return None;
        }
        for app in self.apps.values_mut().filter(|a| a.out.is_some()) {
            resolve(&self.all, app, target, head);
        }

        self.measure(from, head);

        let order = Order::new(&self.apps);
        let count = order.apps.len();
        let n = (target - from) as usize;
        let mut system = vec![0.0f32; n * 2];
        let mut outs = vec![vec![0.0f32; n * 2]; self.outputs];
        let (mut vals, mut known, mut own) = (vec![[0.0f32; 2]; count], vec![false; count], vec![[0.0f32; 2]; count]);
        for k in 0..n {
            let x = from + k as i64;
            order.at(x, &mut vals, &mut known, &mut own);
            if let Some(mut e) = self.all.get(x) {
                for i in 0..count {
                    if known[i] {
                        e[0] -= own[i][0];
                        e[1] -= own[i][1];
                    }
                }
                system[2 * k] = e[0];
                system[2 * k + 1] = e[1];
            }
            for (i, a) in order.apps.iter().enumerate() {
                let Some(o) = a.out.filter(|o| *o < self.outputs) else { continue };
                outs[o][2 * k] = own[i][0];
                outs[o][2 * k + 1] = own[i][1];
            }
        }
        self.out_at = Some(target);

        let cutoff = from - KEEP;
        self.all.trim(cutoff);
        for app in self.apps.values_mut() {
            app.tape.trim(cutoff - MAX_LAG);
            while app.segs.len() > 1 && app.segs[1].from <= cutoff - MAX_LAG {
                app.segs.remove(0);
            }
        }
        Some(Block { start: from, system, outs })
    }
}

impl Mixer {
    /// Compare each app's own sound with its ancestors' recordings, over the
    /// lined-up frames that came in since last time (ahead of the output, so
    /// it's settled before a new sound goes out).
    fn measure(&mut self, from: i64, head: i64) {
        let mut m = self.measured_to.unwrap_or(from).max(from);
        let end = head - MAX_LAG;
        if m + CHUNK > end {
            self.measured_to = Some(m);
            return;
        }
        let order = Order::new(&self.apps);
        // Only parent/child pairs need correlation. Advance on the same chunk
        // boundaries so a later app assignment never replays old measurements.
        if order.anc.iter().all(Vec::is_empty) {
            self.measured_to = Some(m + (end - m) / CHUNK * CHUNK);
            return;
        }
        let count = order.apps.len();
        let (mut vals, mut known, mut own) = (vec![[0.0f32; 2]; count], vec![false; count], vec![[0.0f32; 2]; count]);
        // (app, ancestor) → this chunk's dot, own energy, recording energy, frames.
        let mut found: Vec<(usize, usize, Inside)> = Vec::new();
        while m + CHUNK <= end {
            let mut acc: Vec<Vec<(f64, f64, f64, f64)>> = order.anc.iter().map(|a| vec![(0.0, 0.0, 0.0, 0.0); a.len()]).collect();
            for x in m..m + CHUNK {
                order.at(x, &mut vals, &mut known, &mut own);
                for i in 0..count {
                    if !known[i] {
                        continue;
                    }
                    for (k, &j) in order.anc[i].iter().enumerate() {
                        if known[j] {
                            let s = &mut acc[i][k];
                            for c in 0..2 {
                                s.0 += vals[j][c] as f64 * own[i][c] as f64;
                                s.1 += (own[i][c] as f64).powi(2);
                                s.2 += (vals[i][c] as f64).powi(2);
                            }
                            s.3 += 1.0;
                        }
                    }
                }
            }
            for (i, row) in acc.iter().enumerate() {
                for (k, &(dot, own, tape, frames)) in row.iter().enumerate() {
                    // Only where the app itself makes the sound (not what's
                    // left over after taking out what it started).
                    let floor = (AUDIBLE as f64).powi(2) * 2.0 * frames;
                    if frames >= (CHUNK / 2) as f64 && own > floor && own > 0.25 * tape {
                        found.push((i, order.anc[i][k], Inside { dot, own, frames }));
                    }
                }
            }
            m += CHUNK;
        }
        self.measured_to = Some(m);
        let ids = order.ids.clone();
        drop(order);
        for (i, j, c) in found {
            let Some(app) = self.apps.get_mut(&ids[i]) else { continue };
            let s = app.inside.entry(ids[j]).or_default();
            let was = app_holds(s);
            s.dot = s.dot * FADE + c.dot;
            s.own = s.own * FADE + c.own;
            s.frames = s.frames * FADE + c.frames;
            if was != app_holds(s) {
                crate::paths::log(format!(
                    "app audio: app {} is {} the recording of app {}",
                    ids[i],
                    if app_holds(s) { "inside" } else { "not inside" },
                    ids[j]
                ));
            }
        }
    }
}

fn app_holds(s: &Inside) -> bool {
    s.frames < EVIDENCE || s.dot >= 0.5 * s.own
}

/// Find the offsets of `app`'s stretches that will be needed soon.
fn resolve(all: &Tape, app: &mut App, target: i64, head: i64) {
    let tape_head = app.tape.head();
    // A stretch whose offset came from sound that was already playing (a
    // capture or skip in the middle of a held tone) may be off by whole
    // periods; the next sound that starts from silence settles it.
    recheck(all, app, head);
    let count = app.segs.len();
    for i in 0..count {
        if app.segs[i].lag.is_some() {
            continue;
        }
        let closed = i + 1 < count;
        let end = app.segs.get(i + 1).map_or(tape_head, |s| s.from).min(tape_head);
        let mut w = app.segs[i].searched_to.max(app.segs[i].from);
        while w < end && !audible(app.tape.get(w)) {
            w += 1;
        }
        app.segs[i].searched_to = w;
        if w >= end {
            continue; // nothing to hear (yet)
        }
        let len = (end - w).min(WINDOW);
        // The output gets there within ~20 ms: use what there is.
        let urgent = w - MAX_LAG <= target + SECOND / 50;
        let enough = (len == WINDOW || closed) && head >= w + len + MAX_LAG;
        if len < MIN_WINDOW || !(enough || urgent) {
            continue;
        }
        let previous = app.segs[..i].iter().rev().find_map(|s| s.lag);
        let lag = previous
            .filter(|&l| cancels(all, &app.tape, w, len, l))
            .or_else(|| find_lag(all, &app.tape, w, len).filter(|&l| cancels(all, &app.tape, w, len, l)));
        match lag {
            Some(l) => {
                app.segs[i].lag = Some(l);
                if let Some(af) = app.segs[i].all_from.take() {
                    let low = if i > 0 { app.segs[i - 1].from + 1 } else { i64::MIN };
                    let high = app.segs.get(i + 1).map_or(i64::MAX, |n| n.from - 1);
                    app.segs[i].from = (af - l).clamp(low, high.max(low));
                }
            }
            // Didn't line up; try the next stretch of sound.
            None => app.segs[i].searched_to = w + len,
        }
    }
}

/// Check known offsets against sounds that start from silence, and split the
/// stretch where a clearly better offset shows up.
fn recheck(all: &Tape, app: &mut App, head: i64) {
    const QUIET: i64 = SECOND / 20;
    let tape_head = app.tape.head();
    let mut i = 0;
    while i < app.segs.len() {
        let Some(lag) = app.segs[i].lag else {
            i += 1;
            continue;
        };
        let end = app.segs.get(i + 1).map_or(tape_head, |s| s.from).min(tape_head);
        let mut f = app.segs[i].checked_to.max(app.segs[i].from + QUIET);
        let mut quiet = 0;
        let mut onset = None;
        // Count quiet frames from a little before, so an onset right at the
        // start of the scan is seen.
        for q in (f - QUIET).max(app.segs[i].from)..f {
            quiet = if audible(app.tape.get(q)) { 0 } else { quiet + 1 };
        }
        while f < end {
            if audible(app.tape.get(f)) {
                if quiet >= QUIET {
                    onset = Some(f);
                    break;
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
            f += 1;
        }
        let Some(on) = onset else {
            app.segs[i].checked_to = (end - QUIET).max(app.segs[i].checked_to);
            i += 1;
            continue;
        };
        let w = on - SECOND / 100;
        if w + WINDOW > end || head < w + WINDOW + MAX_LAG {
            app.segs[i].checked_to = on - QUIET; // wait for the whole window
            i += 1;
            continue;
        }
        app.segs[i].checked_to = w + WINDOW;
        if let Some(better) = find_lag(all, &app.tape, w, WINDOW).filter(|&l| l != lag) {
            // Better: leaves at least 1% of the app's sound less behind (at the
            // true offset, any other leaves more).
            let energy: f64 = (w..w + WINDOW).filter_map(|f| app.tape.get(f)).map(|s| (s[0] as f64).powi(2) + (s[1] as f64).powi(2)).sum();
            let gain = left(all, &app.tape, w, WINDOW, lag) - left(all, &app.tape, w, WINDOW, better);
            if cancels(all, &app.tape, w, WINDOW, better) && gain > 0.01 * energy {
                app.segs.insert(i + 1, Seg { from: w, lag: Some(better), searched_to: w, checked_to: w + WINDOW, all_from: None });
            }
        }
        i += 1;
    }
}

fn audible(s: Option<[f32; 2]>) -> bool {
    s.is_some_and(|s| s[0].abs() > AUDIBLE || s[1].abs() > AUDIBLE)
}

/// What's left of `all` after subtracting `app` at `lag`, over `w..w+len`.
fn left(all: &Tape, app: &Tape, w: i64, len: i64, lag: i64) -> f64 {
    (w..w + len)
        .map(|f| {
            let (x, y) = (all.get(f + lag).unwrap_or_default(), app.get(f).unwrap_or_default());
            ((x[0] - y[0]) as f64).powi(2) + ((x[1] - y[1]) as f64).powi(2)
        })
        .sum()
}

/// The offset at which `app`'s frames `w..w+len` best match `all`.
///
/// Two estimates from one pair of FFTs: whitened cross-correlation
/// (GCC-PHAT, mostly whitened), where every frequency counts about the same so
/// held notes, which match at every multiple of their period, don't outvote
/// the rest of the sound; and plain cross-correlation, which goes by where
/// sounds start and stop (the only clue for a pure tone, like a ping). If
/// they disagree, the one that leaves less behind wins.
fn find_lag(all: &Tape, app: &Tape, w: i64, len: i64) -> Option<i64> {
    let n = ((len + 2 * MAX_LAG) as usize).next_power_of_two();
    let mut a = vec![(0.0f64, 0.0f64); n];
    for i in 0..len {
        a[i as usize].0 = app.mono(w + i) as f64;
    }
    let mut e = vec![(0.0f64, 0.0f64); n];
    for i in 0..len + 2 * MAX_LAG {
        e[i as usize].0 = all.mono(w - MAX_LAG + i) as f64;
    }
    fft(&mut a, false);
    fft(&mut e, false);
    // conj(A) * E: the cross-correlation's spectrum.
    let mut plain: Vec<(f64, f64)> = a.iter().zip(&e).map(|(&(ar, ai), &(er, ei))| (ar * er + ai * ei, ar * ei - ai * er)).collect();
    let mean = plain.iter().map(|(r, i)| (r * r + i * i).sqrt()).sum::<f64>() / n as f64;
    if mean <= 0.0 {
        return None;
    }
    // Each bin scaled towards unit size (partly: bins where the app has next
    // to nothing stay small instead of adding noise).
    let mut white: Vec<(f64, f64)> = plain
        .iter()
        .map(|&(re, im)| {
            let m = ((re * re + im * im).sqrt() + 1e-9 * mean).powf(0.75);
            (re / m, im / m)
        })
        .collect();
    fft(&mut plain, true);
    fft(&mut white, true);
    // r[o] matches app frame w+i with everything frame w-MAX_LAG+o+i.
    let peak = |r: &[(f64, f64)]| (0..=2 * MAX_LAG as usize).max_by(|&x, &y| r[x].0.total_cmp(&r[y].0)).map(|o| o as i64 - MAX_LAG);
    let (by_white, by_plain) = (peak(&white)?, peak(&plain)?);
    if by_white == by_plain {
        return Some(by_white);
    }
    Some(if left(all, app, w, len, by_plain) < left(all, app, w, len, by_white) { by_plain } else { by_white })
}

/// In-place radix-2 FFT (`buf.len()` a power of two); `inverse` skips the
/// 1/n scaling, which doesn't matter for finding a peak.
fn fft(buf: &mut [(f64, f64)], inverse: bool) {
    let n = buf.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let mut size = 2;
    while size <= n {
        let angle = std::f64::consts::TAU / size as f64 * if inverse { 1.0 } else { -1.0 };
        let (wr, wi) = (angle.cos(), angle.sin());
        for start in (0..n).step_by(size) {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..size / 2 {
                let (ur, ui) = buf[start + k];
                let (xr, xi) = buf[start + k + size / 2];
                let (vr, vi) = (xr * cr - xi * ci, xr * ci + xi * cr);
                buf[start + k] = (ur + vr, ui + vi);
                buf[start + k + size / 2] = (ur - vr, ui - vi);
                (cr, ci) = (cr * wr - ci * wi, cr * wi + ci * wr);
            }
        }
        size <<= 1;
    }
}

/// Whether `all` really holds `app` at offset `lag` over `w..w+len`: how
/// much of the app's sound is in there (the projection of `all` onto it)
/// must be close to all of it. Lined up wrong, it's close to none.
fn cancels(all: &Tape, app: &Tape, w: i64, len: i64, lag: i64) -> bool {
    let (mut dot, mut aa, mut missing) = (0.0f64, 0.0f64, 0);
    for f in w..w + len {
        let Some(e) = all.get(f + lag) else {
            missing += 1;
            continue;
        };
        let a = app.get(f).unwrap_or_default();
        for c in 0..2 {
            dot += e[c] as f64 * a[c] as f64;
            aa += (a[c] as f64).powi(2);
        }
    }
    missing < len / 2 && aa > 1e-9 && (dot / aa - 1.0).abs() < 0.2
}

/// How many apps inside System get a track of their own; more go to Other.
pub const SYSTEM_SLOTS: usize = 6;

/// The tracks the recorder records, all `DELAY` late: System (everything not
/// on a track of its own), then the apps on their own track (in settings
/// order), then the System app slots.
pub struct Tracks {
    pub system: Arc<Source>,
    pub apps: Vec<Arc<Source>>,
}

/// Start recording per app. `own` are the apps on their own track (exe names
/// without ".exe", e.g. "discord"); `split_system` gives other apps a slot
/// each while they make sound. A slot isn't handed to another app until it
/// has been quiet for `hold` (so a clip never mixes up two apps' names).
/// `None` where Windows can't record per app (before Windows 10 2004).
pub fn open(own: &[String], split_system: bool, hold: Duration) -> Option<Tracks> {
    let (tx, rx) = crossbeam_channel::unbounded::<(AppId, Packet)>();
    let all = {
        let tx = tx.clone();
        Client::start(std::process::id(), false, move |p| tx.send((0, p)).is_ok())
    };
    if !all.wait_ready() {
        crate::paths::log("process loopback unavailable; recording system audio as one track");
        return None;
    }
    let new = |kind: SourceKind, label: &str| {
        let s = Source::new_fed(kind, RATE, CHANNELS);
        s.set_label(label);
        s
    };
    let system = new(SourceKind::System, "System");
    let mut apps: Vec<Arc<Source>> = own.iter().map(|name| new(SourceKind::App, &guess_name(name))).collect();
    if split_system {
        apps.extend((0..SYSTEM_SLOTS).map(|_| new(SourceKind::SystemApp, "")));
    }
    let own = own.to_vec();
    let system_weak = Arc::downgrade(&system);
    let outs: Vec<Weak<Source>> = apps.iter().map(Arc::downgrade).collect();
    std::thread::Builder::new()
        .name("raven-app-audio".into())
        .spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            let mut engine = Engine {
                mixer: Mixer::new(outs.len()),
                own,
                split_system,
                hold,
                system: system_weak,
                outs,
                caps: Vec::new(),
                slots: vec![None; if split_system { SYSTEM_SLOTS } else { 0 }],
                tx,
                next_id: 1,
                sessions: proc_audio::Sessions::new(),
                procs: HashMap::new(),
                ignored: Vec::new(),
            };
            engine.run(all, rx);
        })
        .ok()?;
    Some(Tracks { system, apps })
}

/// "discord" → "Discord", until the app runs and its own name is known.
fn guess_name(exe: &str) -> String {
    let mut c = exe.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Whether a running exe ("discordptb.exe") is the app `name` ("discord").
pub fn exe_is(exe: &str, name: &str) -> bool {
    let stem = exe.strip_suffix(".exe").unwrap_or(exe);
    stem == name || (name == "discord" && (stem == "discordptb" || stem == "discordcanary"))
}

/// Never their own track: Explorer starts most apps, so its tree is nearly
/// everything (its own sounds stay in Other).
const NOT_APPS: [&str; 1] = ["explorer.exe"];

struct Cap {
    id: AppId,
    /// The app's top process; the capture covers its tree.
    root: u32,
    /// The root's ancestors when the capture started, nearest first.
    chain: Vec<u32>,
    /// Index into `own`, for an app on its own track.
    own: Option<usize>,
    /// The System slot it has, if any.
    slot: Option<usize>,
    name: String,
    _client: Client,
}

struct Engine {
    own: Vec<String>,
    split_system: bool,
    hold: Duration,
    system: Weak<Source>,
    /// Outputs: the own-track apps, then the System slots.
    outs: Vec<Weak<Source>>,
    mixer: Mixer,
    caps: Vec<Cap>,
    /// Which capture each System slot belongs to.
    slots: Vec<Option<AppId>>,
    tx: crossbeam_channel::Sender<(AppId, Packet)>,
    next_id: AppId,
    sessions: proc_audio::Sessions,
    procs: HashMap<u32, proc_audio::Proc>,
    /// App roots not to record (failed to start, or not an app).
    ignored: Vec<u32>,
}

impl Engine {
    fn run(&mut self, _all: Client, rx: crossbeam_channel::Receiver<(AppId, Packet)>) {
        let mut next_procs = Instant::now();
        let mut next_sessions = Instant::now();
        let mut next_device = Instant::now() + Duration::from_secs(5);
        while let Some(system) = self.system.upgrade() {
            while let Ok((id, p)) = rx.try_recv() {
                if id == 0 {
                    self.mixer.push_all(&p);
                } else {
                    self.mixer.push_app(id, &p);
                }
            }
            let now = Instant::now();
            if now >= next_procs {
                next_procs = now + Duration::from_secs(1);
                self.procs = proc_audio::processes();
                self.update_own();
                self.reap();
                self.relink();
            }
            if self.split_system {
                if now >= next_device {
                    next_device = now + Duration::from_secs(5);
                    self.sessions.refresh(); // follow a new default output
                }
                if now >= next_sessions {
                    next_sessions = now + Duration::from_millis(100);
                    self.update_sessions();
                }
                self.assign_slots();
            }
            if let Some(b) = self.mixer.process() {
                system.push(&b.system);
                for (o, w) in self.outs.iter().enumerate() {
                    if let Some(s) = w.upgrade() {
                        s.push(&b.outs[o]);
                    }
                }
            }
            drop(system);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn start(&mut self, root: u32, own: Option<usize>) -> AppId {
        let id = self.next_id;
        self.next_id += 1;
        let tx = self.tx.clone();
        let client = Client::start(root, true, move |p| tx.send((id, p)).is_ok());
        let name = crate::foreground::exe_path(root)
            .map(|p| crate::foreground::app_display_name(&p))
            .unwrap_or_else(|| self.procs.get(&root).map(|p| guess_name(p.exe.trim_end_matches(".exe"))).unwrap_or_default());
        crate::paths::log(format!("app audio: recording {name} (app {id}, pid {root}){}", if own.is_some() { " on its own track" } else { "" }));
        self.mixer.add_app(id);
        if let Some(i) = own {
            self.mixer.set_output(id, Some(i));
            if let Some(s) = self.outs[i].upgrade() {
                s.set_label(&name);
            }
        }
        self.caps.push(Cap { id, root, chain: proc_audio::ancestors(&self.procs, root), own, slot: None, name, _client: client });
        id
    }

    fn stop(&mut self, id: AppId) {
        if let Some(i) = self.caps.iter().position(|c| c.id == id) {
            let cap = self.caps.remove(i);
            if let Some(s) = cap.slot {
                self.slots[s] = None; // the slot keeps its name until it's reused
            }
            self.mixer.remove_app(id);
        }
    }

    /// Keep each own-track app's capture on its current top process.
    fn update_own(&mut self) {
        for i in 0..self.own.len() {
            let name = self.own[i].clone();
            let matching: Vec<u32> = self.procs.iter().filter(|(_, p)| exe_is(&p.exe, &name)).map(|(pid, _)| *pid).collect();
            let root = matching
                .iter()
                .copied()
                .filter(|pid| !self.procs.get(pid).is_some_and(|p| matching.contains(&p.parent)))
                .min();
            let current = self.caps.iter().find(|c| c.own == Some(i)).map(|c| (c.id, c.root));
            if current.map(|(_, r)| r) == root {
                continue;
            }
            if let Some((id, _)) = current {
                self.stop(id);
            }
            if let Some(root) = root {
                self.start(root, Some(i));
            }
        }
    }

    /// Stop recording apps that quit.
    fn reap(&mut self) {
        let gone: Vec<AppId> = self.caps.iter().filter(|c| !self.procs.contains_key(&c.root)).map(|c| c.id).collect();
        for id in gone {
            self.stop(id);
        }
        self.ignored.retain(|pid| self.procs.contains_key(pid));
    }

    /// Tell the mixer which recorded apps hold which (a launcher's tree holds
    /// what it started).
    fn relink(&mut self) {
        for c in &self.caps {
            let ancestors: Vec<AppId> =
                c.chain.iter().filter_map(|pid| self.caps.iter().find(|o| o.root == *pid).map(|o| o.id)).collect();
            self.mixer.set_ancestors(c.id, ancestors);
        }
    }

    /// Start recording apps that opened audio.
    fn update_sessions(&mut self) {
        let me = std::process::id();
        let mut refreshed = false;
        for pid in self.sessions.pids() {
            if pid == me {
                continue;
            }
            if !self.procs.contains_key(&pid) && !refreshed {
                self.procs = proc_audio::processes();
                refreshed = true;
            }
            let root = proc_audio::app_root(&self.procs, pid);
            if self.ignored.contains(&root) || self.caps.iter().any(|c| c.root == root) {
                continue;
            }
            let Some(exe) = self.procs.get(&root).map(|p| p.exe.clone()) else { continue };
            let raven_child = proc_audio::ancestors(&self.procs, root).contains(&me);
            if raven_child || NOT_APPS.contains(&exe.as_str()) || self.own.iter().any(|n| exe_is(&exe, n)) {
                self.ignored.push(root);
                continue;
            }
            self.start(root, None);
            self.relink();
        }
    }

    /// Give apps that make a sound a System slot: a free one, or one whose
    /// app has been quiet for `hold`.
    fn assign_slots(&mut self) {
        let base = self.own.len();
        let wanting: Vec<AppId> = self
            .caps
            .iter()
            .filter(|c| c.own.is_none() && c.slot.is_none() && self.mixer.heard(c.id, SECOND / 10))
            .map(|c| c.id)
            .collect();
        for id in wanting {
            let quiet = |s: usize| self.outs[base + s].upgrade().is_none_or(|src| !src.heard_within(self.hold));
            let Some(s) = (0..self.slots.len())
                .find(|&s| self.slots[s].is_none() && quiet(s))
                .or_else(|| (0..self.slots.len()).find(|&s| quiet(s)))
            else {
                continue; // all busy: it stays in Other
            };
            if let Some(old) = self.slots[s] {
                self.mixer.set_output(old, None);
                if let Some(c) = self.caps.iter_mut().find(|c| c.id == old) {
                    c.slot = None;
                }
            }
            self.slots[s] = Some(id);
            let Some(cap) = self.caps.iter_mut().find(|c| c.id == id) else { continue };
            cap.slot = Some(s);
            if let Some(src) = self.outs[base + s].upgrade() {
                src.set_label(&cap.name);
            }
            self.mixer.set_output(id, Some(base + s));
            crate::paths::log(format!("app audio: {} gets System track {}", cap.name, s + 1));
        }
    }
}

/// Apps playing sound right now (exe name without ".exe", display name), for
/// picking apps to put on their own track. Blocks for a moment.
pub fn apps_with_sound() -> Vec<(String, String)> {
    std::thread::spawn(|| {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let procs = proc_audio::processes();
        let me = std::process::id();
        let mut out: Vec<(String, String)> = Vec::new();
        for pid in proc_audio::Sessions::new().pids() {
            let root = proc_audio::app_root(&procs, pid);
            let Some(p) = procs.get(&root) else { continue };
            if root == me || NOT_APPS.contains(&p.exe.as_str()) || proc_audio::ancestors(&procs, root).contains(&me) {
                continue;
            }
            let stem = p.exe.trim_end_matches(".exe").to_string();
            if out.iter().any(|(s, _)| *s == stem) {
                continue;
            }
            let name = crate::foreground::exe_path(root).map(|x| crate::foreground::app_display_name(&x)).unwrap_or_else(|| guess_name(&stem));
            out.push((stem, name));
        }
        out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        out
    })
    .join()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic noise in [-1, 1].
    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
        }
    }

    /// A made-up sound: noisy chords that come and go (`on` = which seconds
    /// play), so there are silent gaps like real apps have.
    fn sound(seed: u64, secs: usize, on: impl Fn(usize) -> bool, level: f32) -> Vec<[f32; 2]> {
        let mut n = Noise(seed);
        let f = 200.0 + seed as f32 * 37.0;
        (0..secs * SECOND as usize)
            .map(|i| {
                if !on(i / SECOND as usize) {
                    return [0.0; 2];
                }
                let t = i as f32 / RATE as f32;
                let v = level * (0.5 * (t * f * std::f32::consts::TAU).sin() + 0.3 * (t * f * 1.5 * std::f32::consts::TAU).sin() + 0.2 * n.next());
                [v, v * 0.8]
            })
            .collect()
    }

    fn mix(parts: &[&Vec<[f32; 2]>]) -> Vec<[f32; 2]> {
        (0..parts[0].len()).map(|i| parts.iter().fold([0.0; 2], |s, p| [s[0] + p[i][0], s[1] + p[i][1]])).collect()
    }

    /// One simulated recording: what it hears, and how its timestamps are off
    /// (`err` frames, changing at the given frames like a real skip does).
    struct Rec<'a> {
        id: Option<AppId>,
        sound: &'a [[f32; 2]],
        /// (from frame, timestamp error in frames) — sorted.
        err: Vec<(usize, i64)>,
        /// Starts at this frame (a capture that begins late).
        start: usize,
    }

    /// Run the recordings through a mixer in 10 ms packets; returns system
    /// and outputs, indexed by everything-frame.
    fn run(recs: &[Rec], outputs: usize, setup: impl Fn(&mut Mixer)) -> (Vec<[f32; 2]>, Vec<Vec<[f32; 2]>>) {
        let len = recs[0].sound.len();
        let mut m = Mixer::new(outputs);
        let mut system = vec![[f32::NAN; 2]; len];
        let mut outs = vec![vec![[f32::NAN; 2]; len]; outputs];
        let mut set_up = false;
        for p in 0..len / 480 {
            for r in recs {
                let at = p * 480;
                if at < r.start {
                    continue;
                }
                let err = r.err.iter().rev().find(|(f, _)| *f <= at).map_or(0, |(_, e)| *e);
                let qpc = u64::try_from(1_000_000_000i64 + (at as i64 + err) * 10_000_000 / SECOND).unwrap();
                let samples: Vec<f32> = r.sound[at..at + 480].iter().flat_map(|s| [s[0], s[1]]).collect();
                let packet = Packet { qpc, flags: 0, samples };
                match r.id {
                    None => m.push_all(&packet),
                    Some(id) => m.push_app(id, &packet),
                }
            }
            if !set_up {
                setup(&mut m);
                set_up = true;
            }
            if let Some(b) = m.process() {
                for k in 0..b.system.len() / 2 {
                    let Ok(x) = usize::try_from(b.start + k as i64) else { continue };
                    system[x] = [b.system[2 * k], b.system[2 * k + 1]];
                    for o in 0..outputs {
                        outs[o][x] = [b.outs[o][2 * k], b.outs[o][2 * k + 1]];
                    }
                }
            }
        }
        (system, outs)
    }

    /// How far `got` is from `want` over frames `range`, in dB relative to
    /// `want` (-inf = exact; below -60 is inaudible).
    fn error_db(got: &[[f32; 2]], want: &[[f32; 2]], range: std::ops::Range<usize>) -> f64 {
        let (mut err, mut sig) = (0.0f64, 0.0f64);
        for i in range {
            for c in 0..2 {
                err += (got[i][c] as f64 - want[i][c] as f64).powi(2);
                sig += (want[i][c] as f64).powi(2);
            }
        }
        10.0 * (err.max(1e-30) / sig.max(1e-30)).log10()
    }

    const S: usize = SECOND as usize;


    #[test]
    fn takes_an_app_out_of_system_despite_offsets_and_skips() {
        let game = sound(1, 12, |_| true, 0.3);
        let music = sound(2, 12, |s| s != 4 && s != 5, 0.2);
        let all = mix(&[&game, &music]);
        // Music's timestamps are off by 237 frames, then by -150 after a skip
        // at 3 s, while the everything recording skips at 7.5 s.
        let recs = [
            Rec { id: None, sound: &all, err: vec![(0, 0), (S * 15 / 2, 984)], start: 0 },
            Rec { id: Some(1), sound: &music, err: vec![(0, 237), (3 * S, -150)], start: 0 },
        ];
        let (system, outs) = run(&recs, 1, |m| {
            m.add_app(1);
            m.set_output(1, Some(0));
        });
        // The everything recording's frames after its skip are placed 984 late.
        let shifted = |v: &[[f32; 2]]| -> Vec<[f32; 2]> {
            (0..v.len()).map(|x| if x < S * 15 / 2 { v[x] } else { v.get(x.wrapping_sub(984)).copied().unwrap_or_default() }).collect()
        };
        let (game_at, music_at) = (shifted(&game), shifted(&music));
        let end = 11 * S;
        assert!(error_db(&system, &game_at, S..S * 15 / 2) < -100.0, "system before the skip: {}", error_db(&system, &game_at, S..S * 15 / 2));
        assert!(error_db(&system, &game_at, S * 15 / 2 + 984..end) < -100.0, "system after the skip");
        // (The skip leaves a 984-frame hole in the everything recording that
        // stands for no time at all; what comes out there doesn't matter.)
        assert!(error_db(&outs[0], &music_at, S..S * 15 / 2) < -100.0, "music on its own");
        assert!(error_db(&outs[0], &music_at, S * 15 / 2 + 984..end) < -100.0, "music on its own after the skip");
    }

    #[test]
    fn launcher_minus_the_app_it_started() {
        let game = sound(3, 8, |_| true, 0.3);
        let launcher = sound(4, 8, |s| s % 3 == 0, 0.1);
        let music = sound(5, 8, |s| s >= 2, 0.2);
        let launcher_tree = mix(&[&launcher, &music]);
        let all = mix(&[&game, &launcher_tree]);
        let recs = [
            Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 },
            Rec { id: Some(1), sound: &launcher_tree, err: vec![(0, 470)], start: 0 },
            Rec { id: Some(2), sound: &music, err: vec![(0, -106)], start: 0 },
        ];
        let (system, outs) = run(&recs, 2, |m| {
            m.add_app(1);
            m.add_app(2);
            m.set_ancestors(2, vec![1]);
            m.set_output(1, Some(0));
            m.set_output(2, Some(1));
        });
        let r = S..7 * S;
        assert!(error_db(&system, &game, r.clone()) < -100.0, "system: {}", error_db(&system, &game, r.clone()));
        assert!(error_db(&outs[0], &launcher, r.clone()) < -100.0, "launcher's own: {}", error_db(&outs[0], &launcher, r.clone()));
        assert!(error_db(&outs[1], &music, r.clone()) < -100.0, "music: {}", error_db(&outs[1], &music, r));
    }

    #[test]
    fn a_grandchild_windows_left_out_of_the_launchers_recording() {
        // Flow Launcher started Steam and Spotify, Steam started a game. The
        // launcher's recording has Steam's and Spotify's sound but not the
        // game's; Steam's has the game.
        let game = sound(11, 10, |_| true, 0.3);
        let store = sound(12, 10, |s| s % 4 == 1, 0.1);
        let launcher = sound(13, 10, |s| s % 3 == 2, 0.1);
        let music = sound(14, 10, |s| s >= 1, 0.2);
        let ding = sound(15, 10, |s| s == 6, 0.2);
        let all = mix(&[&game, &store, &launcher, &music, &ding]);
        let launcher_rec = mix(&[&launcher, &store, &music]);
        let store_rec = mix(&[&store, &game]);
        let recs = [
            Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 },
            Rec { id: Some(1), sound: &launcher_rec, err: vec![(0, 311)], start: 0 },
            Rec { id: Some(2), sound: &store_rec, err: vec![(0, -207)], start: 0 },
            Rec { id: Some(3), sound: &game, err: vec![(0, 145)], start: 0 },
            Rec { id: Some(4), sound: &music, err: vec![(0, -88)], start: 0 },
        ];
        let (system, outs) = run(&recs, 4, |m| {
            for id in 1..=4 {
                m.add_app(id);
                m.set_output(id, Some(id as usize - 1));
            }
            m.set_ancestors(2, vec![1]);
            m.set_ancestors(3, vec![2, 1]);
            m.set_ancestors(4, vec![1]);
        });
        let r = 2 * S..9 * S;
        for (o, want, what) in [(0, &launcher, "launcher"), (1, &store, "store"), (2, &game, "game"), (3, &music, "music")] {
            let e = error_db(&outs[o], want, r.clone());
            assert!(e < -60.0, "{what}: {e:.1} dB");
        }
        let e = error_db(&system, &ding, r);
        assert!(e < -60.0, "Other should be just the ding: {e:.1} dB");
    }

    /// How much CPU the mixer takes: 30 s of a game, music, a launcher and
    /// a browser with offsets. `cargo test --release mixer_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mixer_cost() {
        let secs = 30;
        let game = sound(21, secs, |_| true, 0.3);
        let music = sound(22, secs, |_| true, 0.2);
        let launcher = sound(23, secs, |s| s % 5 == 0, 0.1);
        let browser = sound(24, secs, |s| s % 3 == 0, 0.1);
        let all = mix(&[&game, &music, &launcher, &browser]);
        let tree = mix(&[&launcher, &music]);
        let recs = [
            Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 },
            Rec { id: Some(1), sound: &tree, err: vec![(0, 300)], start: 0 },
            Rec { id: Some(2), sound: &music, err: vec![(0, -120)], start: 0 },
            Rec { id: Some(3), sound: &game, err: vec![(0, 50), (10 * S, 900)], start: 0 },
            Rec { id: Some(4), sound: &browser, err: vec![(0, -40)], start: 0 },
        ];
        let t = std::time::Instant::now();
        run(&recs, 8, |m| {
            for id in 1..=4 {
                m.add_app(id);
                m.set_output(id, Some(id as usize - 1));
            }
            m.set_ancestors(2, vec![1]);
        });
        let took = t.elapsed().as_secs_f64();
        println!("mixer: {took:.2} s for {secs} s of audio = {:.1}% of one core", took / secs as f64 * 100.0);
    }

    #[test]
    fn independent_tracks_advance_the_measurement_clock() {
        let mut mixer = Mixer::new(2);
        for id in 1..=2 {
            mixer.add_app(id);
            mixer.set_output(id, Some(id as usize - 1));
        }
        mixer.measure(0, MAX_LAG + 3 * CHUNK + 12);
        assert_eq!(mixer.measured_to, Some(3 * CHUNK));
        mixer.set_ancestors(2, vec![1]);
        mixer.measure(0, MAX_LAG + 4 * CHUNK);
        assert_eq!(mixer.measured_to, Some(4 * CHUNK));
    }

    #[test]
    #[ignore = "synthetic independent app benchmark"]
    fn independent_mixer_cost() {
        for active in [false, true] {
            let a = sound(101, 30, |_| active, 0.1);
            let b = sound(102, 30, |_| active, 0.1);
            let all = mix(&[&a, &b]);
            let recs = [
                Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 },
                Rec { id: Some(1), sound: &a, err: vec![(0, 50)], start: 0 },
                Rec { id: Some(2), sound: &b, err: vec![(0, -100)], start: 0 },
            ];
            let t = std::time::Instant::now();
            run(&recs, 8, |m| {
                for id in 1..=2 {
                    m.add_app(id);
                    m.set_output(id, Some(id as usize - 1));
                }
            });
            println!("independent active={active}: {:?}", t.elapsed());
        }
    }

    #[test]
    fn short_beeps_cancel() {
        // A ping: a 1 kHz tone for 150 ms, every second, under a game.
        let game = sound(6, 6, |_| true, 0.3);
        let ping: Vec<[f32; 2]> = (0..6 * S)
            .map(|i| {
                let t = (i % S) as f32 / RATE as f32;
                let v = if t < 0.15 { 0.4 * (t * 1000.0 * std::f32::consts::TAU).sin() } else { 0.0 };
                [v, v]
            })
            .collect();
        let all = mix(&[&game, &ping]);
        let recs = [
            Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 },
            Rec { id: Some(1), sound: &ping, err: vec![(0, 63), (2 * S + S / 2, 2281)], start: 0 },
        ];
        let (system, _) = run(&recs, 1, |m| {
            m.add_app(1);
            m.set_output(1, Some(0));
        });
        let e = error_db(&system, &game, S..5 * S);
        assert!(e < -40.0, "system still has the ping: {e:.1} dB");
    }

    #[test]
    fn leaves_sound_alone_when_it_cant_line_up() {
        // An app whose sound isn't in the everything recording (can't happen
        // for real, but nothing that doesn't cancel may be subtracted).
        let game = sound(7, 5, |_| true, 0.3);
        let stray = sound(8, 5, |_| true, 0.2);
        let recs = [Rec { id: None, sound: &game, err: vec![(0, 0)], start: 0 }, Rec { id: Some(1), sound: &stray, err: vec![(0, 0)], start: 0 }];
        let (system, _) = run(&recs, 1, |m| {
            m.add_app(1);
            m.set_output(1, Some(0));
        });
        assert!(error_db(&system, &game, S..4 * S) < -100.0);
    }

    #[test]
    fn apps_without_an_output_stay_in_system() {
        let game = sound(9, 5, |_| true, 0.3);
        let music = sound(10, 5, |_| true, 0.2);
        let all = mix(&[&game, &music]);
        let recs = [Rec { id: None, sound: &all, err: vec![(0, 0)], start: 0 }, Rec { id: Some(1), sound: &music, err: vec![(0, 99)], start: 0 }];
        let (system, _) = run(&recs, 1, |m| m.add_app(1));
        assert!(error_db(&system, &all, S..4 * S) < -100.0);
    }
}
