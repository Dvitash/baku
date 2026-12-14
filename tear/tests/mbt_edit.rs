//! M-EDIT: a shrinkable, deterministic program against the public Project
//! API. The reference copy owns only plain clip parameters, two stacks and
//! named states. It never calls the timeline planner, formatter or mixer.
#[path = "support/edit.rs"]
mod edit;

use anyhow::{Context, Result, ensure};
use ba_edit::{Item, Op, Project, Timeline, codec::Video, time::Rate};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path};
use tear_pbt::prelude::*;

const NAMES: [&str; 2] = ["main", "alt"];
const LEVELS: [f32; 3] = [0.03125, 0.125, 0.25];
const HERO_ORIGIN: i32 = 3086;
const TAIL_ORIGIN: i32 = -7;

#[derive(Debug, Clone)]
enum Action {
    AddMedia(u8),
    Select(bool),
    SwapTake(bool),
    Cut(u8),
    Trim(u8),
    Retime(u8),
    Slip,
    MixStem(u8, u8),
    Save(u8),
    Restore(u8),
    Undo,
    Redo,
    BranchAfterUndo,
    BranchAfterRestore(u8),
    Reload,
    Build,
}

fn generate() -> Gen<Action> {
    use Action::*;
    r#gen::tuple((r#gen::u8_range(0..=16), r#gen::u8_range(0..=11))).map(|(kind, x)| match kind {
        0 => AddMedia(x),
        1 => Select(x % 2 == 1),
        2 => SwapTake(x % 2 == 1),
        3 => Cut(3 + x % 5),
        4 => Trim(9 + x % 6),
        5 => Retime(x % 5),
        6 | 7 => MixStem(x % 3, 1 + x % 6),
        8 => Save(x % 2),
        9 => Restore(x % 2),
        10 => Undo,
        11 => Redo,
        12 => BranchAfterUndo,
        13 => BranchAfterRestore(x % 2),
        14 => Reload,
        15 => Slip,
        _ => Build,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cut {
    alt: bool,
    split: u8,
    end: u8,
    timing: u8,
    slip: u8,
    voice: u8,
    quarter_gain: u8,
}
impl Cut {
    fn frame(self, f: u8) -> u8 {
        if f >= self.split {
            return 160 + (f - self.split);
        }
        let source = match self.timing {
            0 => f,
            1 => f * self.split.div_ceil(2) / self.split,
            2 => 2 * f,
            3 if f < 2 => 0,
            3 => 1 + 2 * (f - 2),
            4 => 12 - f,
            _ => unreachable!(),
        };
        (if self.alt { 64 } else { 16 }) + source + self.slip
    }

    fn clips(self) -> Vec<Op> {
        let n = self.split;
        let (start, knots) = match self.timing {
            0 => (0, vec![]),
            1 => (0, vec![[0, 0], [n, n.div_ceil(2)]]),
            2 => (0, vec![[0, 0], [n, 2 * n]]),
            3 => (0, vec![[0, 0], [2, 1], [n, 1 + 2 * (n - 2)]]),
            4 => (12, vec![[0, 12], [n, 12 - n]]),
            _ => unreachable!(),
        };
        let origin = HERO_ORIGIN + i32::from(self.slip);
        let knots: Vec<_> = knots
            .into_iter()
            .map(|[t, f]| [i32::from(t), origin + i32::from(f)])
            .collect();
        serde_json::from_value(json!([
            {"op":"clip.set","clip":{"id":"A","shot":"hero","at":[0,n],"source_in":origin+start,"ramp":knots}},
            {"op":"clip.set","clip":{"id":"B","shot":"tail","at":[n,self.end],"source_in":TAIL_ORIGIN}}
        ])).unwrap()
    }
}

#[derive(Debug, Clone)]
struct State {
    active: usize,
    cuts: Vec<Cut>,
    bin: BTreeMap<String, u8>,
}
type Saved = (u64, State);

struct Machine {
    p: Project,
    state: State,
    undo: Vec<Saved>,
    redo: Vec<Saved>,
    marks: BTreeMap<String, Saved>,
    rev: u64,
    committed: Vec<Vec<u8>>,
}

fn open(root: &Path) -> Result<Project> {
    Ok(Project::open(root)?.with_store(ba_frames::Store::new(root.join(".test-source"))))
}

impl Machine {
    fn new(root: &Path) -> Result<Self> {
        let p = open(root)?;
        // IDs are visible in eight large black/white luma bars. This also
        // exercises frame-numbered ingestion, handles and immutable blobs.
        let reel = |name: &str, base: u8, origin: i32| -> Result<serde_json::Value> {
            let dir = root.join(name);
            fs::create_dir(&dir)?;
            let mut events = vec![];
            for i in 0..14 {
                let source = origin + i32::from(i);
                let id = base + i;
                edit::bars(id).save(ba_frames::path(&dir, source))?;
                // One trigger per source picture. Its identity can be
                // compared directly with the ID decoded from the movie.
                events.push(json!({"id":format!("hit{id}"),"kind":"contact",
                    "source_frame":source,"sample_offset":i32::from(id)-80}));
            }
            Ok(json!({"available":[origin,origin+14],"events":events,
                "source":{"kind":"frames","directory":name}}))
        };
        for (i, a) in LEVELS.iter().enumerate() {
            edit::wave(&root.join(format!("v{i}.wav")), *a, 30_000);
        }
        let t: Timeline = serde_json::from_value(json!({
            "schema":"baku.edit/1","canvas":edit::SIZE,"rate":[24,1],
            "shots":{"hero":{"pick":"a","takes":{"a":reel("a",16,HERO_ORIGIN)?,"b":reel("b",64,HERO_ORIGIN)?}},
                     "tail":{"pick":"c","takes":{"c":reel("c",160,TAIL_ORIGIN)?}}},
            "clips":[{"id":"A","shot":"hero","at":[0,5],"source_in":HERO_ORIGIN},
                     {"id":"B","shot":"tail","at":[5,10],"source_in":TAIL_ORIGIN}],
            "stems":[{"id":"vox","source":"v0.wav","role":"dialogue"}]
        }))?;
        p.init(t)?;
        let cut = Cut {
            alt: false,
            split: 5,
            end: 10,
            timing: 0,
            slip: 0,
            voice: 0,
            quarter_gain: 4,
        };
        let state = State {
            active: 0,
            cuts: vec![cut],
            bin: BTreeMap::new(),
        };
        let mut m = Self {
            p,
            state,
            undo: vec![],
            redo: vec![],
            marks: BTreeMap::new(),
            rev: 0,
            committed: vec![],
        };
        m.check()?;
        Ok(m)
    }

    /// M-EDIT-1. Check *every* earlier commit after *every* attempted
    /// operation, including illegal history transitions and reloads.
    fn check(&mut self) -> Result<()> {
        let head = self.p.summary()?;
        ensure!(
            head.revision == self.rev && head.catalog.active == NAMES[self.state.active],
            "M-EDIT-1: head"
        );
        ensure!(
            head.undo == self.undo.last().map(|s| s.0)
                && head.redo == self.redo.last().map(|s| s.0),
            "M-EDIT-1: stacks"
        );
        let marks: BTreeMap<_, _> = self
            .marks
            .iter()
            .map(|(k, (r, _))| (k.clone(), *r))
            .collect();
        ensure!(head.snapshots == marks, "M-EDIT-1: snapshots");
        let history = self.p.directory().join("history/revisions");
        ensure!(
            fs::read_dir(&history)?.count() == self.rev as usize + 1,
            "M-EDIT-1: skipped or extra revision"
        );
        for r in 0..=self.rev as usize {
            let bytes = fs::read(history.join(format!("{r}.json")))?;
            if r == self.committed.len() {
                self.committed.push(bytes);
            } else {
                ensure!(self.committed[r] == bytes, "M-EDIT-1: overwritten r{r}");
            }
        }
        let log = self.p.deltas(0, 256)?;
        ensure!(
            log.iter().map(|d| d.committed.revision).eq(1..=self.rev),
            "M-EDIT-1: unordered log"
        );
        if let Some(last) = log.last() {
            ensure!(last.committed.root == head.root, "M-EDIT-1: root");
        }
        ensure!(
            head.catalog.timelines.len() == self.state.cuts.len(),
            "M-EDIT-2: cut count"
        );
        for (name, k) in &self.state.bin {
            let src = self.p.directory().join(format!("v{k}.wav"));
            ensure!(
                self.p.asset(name)?.blob.sha256 == ba_frames::file_hash(&src)?,
                "M-EDIT-2: bin {name}"
            );
        }
        ensure!(
            head.catalog
                .media
                .keys()
                .filter(|id| id.starts_with("cue"))
                .count()
                == self.state.bin.len(),
            "M-EDIT-2: leaked bin entry"
        );
        for (name, &cut) in NAMES.iter().zip(&self.state.cuts) {
            let t = self.p.timeline(name)?;
            ensure!(
                t.revision == self.rev
                    && t.end() == u32::from(cut.end)
                    && t.clips.len() == 2
                    && t.clips[0].at[1] == u32::from(cut.split),
                "M-EDIT-2: {name} edges"
            );
            let pick = &t.shots["hero"].pick;
            ensure!(
                pick == if cut.alt { "b" } else { "a" },
                "M-EDIT-2: {name} pick"
            );
            // M-EDIT-4: preserve signed origins through sealing and reload.
            // A change of time map or selected take remaps every event.
            let events = t.resolve_events(None)?;
            ensure!(
                events.len() == usize::from(cut.end),
                "M-EDIT-4: missing or extra events"
            );
            for f in 0..cut.end {
                let (i, start, base) = if f < cut.split {
                    (0, HERO_ORIGIN, if cut.alt { 64 } else { 16 })
                } else {
                    (1, TAIL_ORIGIN, 160)
                };
                let clip = &t.clips[i];
                let id = cut.frame(f);
                let source = start + i32::from(id - base);
                ensure!(
                    t.selected(&clip.shot)?.available == [start, start + 14]
                        && clip.source_at(f.into())? == source,
                    "M-EDIT-2: {name} map {f}"
                );
                let e = &events[usize::from(f)];
                ensure!(
                    e.record_frame == u32::from(f)
                        && e.clip_id == clip.id
                        && e.source_frame == source
                        && e.event_id == format!("hit{id}")
                        && e.kind == "contact"
                        && e.sample == i64::from(f) * 2000 + i64::from(id) - 80,
                    "M-EDIT-4: {name} frame {f} expected ID {id}, got {e:?}"
                );
            }
            let window = t.window(None, None, None, 8)?;
            let id = window
                .items
                .iter()
                .find_map(|item| match item {
                    Item::Stem { media, .. } => media.as_deref(),
                    _ => None,
                })
                .context("M-EDIT-2: missing waveform")?;
            let asset = self.p.asset(id)?;
            ensure!(
                t.stems.len() == 1
                    && t.stems[0].sha256 == asset.blob.sha256
                    && 4 * t.stems[0].gain_ratio[0]
                        == u32::from(cut.quarter_gain) * t.stems[0].gain_ratio[1],
                "M-EDIT-2: {name} audio binding"
            );
            let index = self.p.asset_index(id)?;
            ensure!(
                index.peak_levels[0].channels[0][0][1] == LEVELS[cut.voice as usize],
                "M-EDIT-2: {name} waveform"
            );
        }
        Ok(())
    }

    /// M-EDIT-3. Decode each frame of each requested movie, draw no
    /// conclusion from the planner's own segment or timing receipts.
    fn build(&self) -> Result<()> {
        let cut = self.state.cuts[self.state.active];
        let b = self.p.build(Some(self.rev))?;
        let file = self
            .p
            .directory()
            .join("masters")
            .join(b.generation)
            .join("sdr.mp4");
        let ids: Vec<_> = (0..cut.end).map(|f| cut.frame(f)).collect();
        let spec = Video {
            rate: Rate::new(24, 1)?,
            size: edit::SIZE,
            hdr: false,
            crf: 16,
        };
        let decoded = edit::check_movie("M-EDIT-3", &file, spec, &ids);
        ensure!(decoded.iter().any(|s| *s != 0.), "M-EDIT-3: silent master");
        let audio = self.p.audio_source(Some(self.rev))?;
        let n = u64::from(cut.end) * 2000;
        ensure!(audio.samples == n, "M-EDIT-3: sound duration");
        let value = LEVELS[cut.voice as usize] * f32::from(cut.quarter_gain) / 4.;
        for at in [0, n / 2, n - 1] {
            ensure!(
                audio.read(at, 1)? == [value, value],
                "M-EDIT-3: master PCM at {at}"
            );
        }
        Ok(())
    }

    fn step(&mut self, action: Action) -> Result<()> {
        use Action::*;
        let id = format!("op-{}", self.rev + 1);
        let current = (self.rev, self.state.clone());
        match action {
            Reload => self.p = open(self.p.directory())?,
            Build => self.build()?,
            Undo | Redo => {
                let undo = matches!(action, Undo);
                let result = if undo {
                    self.p.undo(self.rev, &id)
                } else {
                    self.p.redo(self.rev, &id)
                };
                let (from, to) = if undo {
                    (&mut self.undo, &mut self.redo)
                } else {
                    (&mut self.redo, &mut self.undo)
                };
                if let Some((_, previous)) = from.pop() {
                    result?;
                    to.push(current);
                    self.state = previous;
                    self.rev += 1;
                } else {
                    ensure!(result.is_err(), "M-EDIT-1: accepted empty stack");
                }
            }
            Save(key) => {
                let label = format!("v{key}");
                let saved = self.p.snapshot_save(self.rev, &id, &label);
                if let std::collections::btree_map::Entry::Vacant(slot) = self.marks.entry(label) {
                    saved?;
                    slot.insert(current);
                    self.rev += 1;
                } else {
                    ensure!(saved.is_err(), "M-EDIT-1: replaced bookmark");
                }
            }
            Restore(key) => {
                let label = format!("v{key}");
                let restored = self.p.snapshot_restore(self.rev, &id, &label);
                if let Some((_, target)) = self.marks.get(&label) {
                    restored?;
                    self.undo.push(current);
                    self.redo.clear();
                    self.rev += 1;
                    self.state = target.clone();
                } else {
                    ensure!(restored.is_err(), "M-EDIT-1: restored absent bookmark");
                }
            }
            BranchAfterUndo | BranchAfterRestore(_) => {
                if let BranchAfterRestore(k) = action {
                    if !self.marks.contains_key(&format!("v{k}")) {
                        self.step(Save(k))?;
                    }
                    self.step(Restore(k))?;
                } else {
                    if self.undo.is_empty() {
                        self.step(SwapTake(true))?;
                    }
                    self.step(Undo)?;
                }
                self.step(SwapTake(!self.state.cuts[self.state.active].alt))?;
                self.step(Redo)?;
            }
            _ => {
                let mut next = self.state.clone();
                let cut = &mut next.cuts[next.active];
                let ops = match action {
                    AddMedia(x) => {
                        let name = format!("cue{}", x % 2);
                        next.bin.insert(name.clone(), x % 3);
                        vec![Op::Media {
                            id: name,
                            path: format!("v{}.wav", x % 3),
                            kind: ba_edit::MediaKind::Dialogue,
                        }]
                    }
                    Select(alt) => {
                        let n = usize::from(alt);
                        let mut ops = Vec::new();
                        if n == next.cuts.len() {
                            next.cuts.push(next.cuts[0]);
                            ops.push(Op::TimelineAdd {
                                id: "alt".into(),
                                copy_from: Some("main".into()),
                            });
                        }
                        next.active = n;
                        ops.push(Op::Select {
                            id: NAMES[n].into(),
                        });
                        ops
                    }
                    SwapTake(alt) => {
                        cut.alt = alt;
                        vec![Op::Pick {
                            shot: "hero".into(),
                            take: if alt { "b" } else { "a" }.into(),
                        }]
                    }
                    Cut(n) => {
                        cut.split = n;
                        cut.clips()
                    }
                    Trim(n) => {
                        cut.end = n;
                        cut.clips()
                    }
                    Retime(n) => {
                        cut.timing = n;
                        cut.clips()
                    }
                    Slip => {
                        cut.slip ^= 1;
                        vec![Op::Slip {
                            clip: "A".into(),
                            delta: if cut.slip == 1 { 1 } else { -1 },
                        }]
                    }
                    MixStem(k, g) => {
                        cut.voice = k;
                        cut.quarter_gain = g;
                        serde_json::from_value(json!([
                            {"op":"stem.set","stem":{"id":"vox","source":format!("v{k}.wav"),"role":"dialogue"}},
                            {"op":"audio.set","stem":"vox","gain_ratio":[g,4]}
                        ]))?
                    }
                    _ => unreachable!(),
                };
                let result = self.p.apply(self.rev, &id, ops.clone())?;
                ensure!(
                    self.p.apply(self.rev, &id, ops)? == result,
                    "M-EDIT-1: non-idempotent edit"
                );
                self.undo.push(current);
                self.redo.clear();
                self.state = next;
                self.rev += 1;
            }
        }
        self.check()
    }
}

/// M-EDIT-1/2/3/4. The explicit traces keep all transition types covered
/// even at one generated case. Shrink programs as ordinary vectors. Bound
/// trial counts rather than the time spent on durable writes and codecs.
#[tear_pbt::test(profile = "pr")]
fn m_edit_project_history_and_presentation() {
    use Action::*;
    property(r#gen::vec(generate(), 10..=24), |cx, program| {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Machine::new(dir.path()).expect("M-EDIT-1: fixture");
        for (i, action) in program.into_iter().enumerate() {
            cx.collect(format!("{action:?}").split('(').next().unwrap());
            m.step(action.clone())
                .unwrap_or_else(|e| panic!("M-EDIT at step {i} {action:?}: {e:#}"));
        }
        m.step(Build).expect("M-EDIT-3: final delivery");
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("M-EDIT")
    .title("Seeded project journal vs independent two-stack and picture model")
    .seed(0xBA_ED_17)
    .runs(6)
    .example(vec![
        Retime(1),
        Cut(7),
        Slip,
        Build,
        Retime(2),
        Build,
        Retime(4),
        Slip,
        Trim(9),
        Build,
        Undo,
        Reload,
        Redo,
    ])
    .example(vec![
        AddMedia(0),
        Save(0),
        Select(true),
        SwapTake(true),
        Cut(7),
        Trim(14),
        Retime(3),
        MixStem(2, 5),
        Build,
        Select(false),
        Build,
        Select(true),
        Undo,
        Undo,
        Save(1),
        Reload,
        Redo,
        Redo,
        BranchAfterUndo,
        Build,
        BranchAfterRestore(0),
        Reload,
        Restore(1),
        Build,
    ])
    .check();
}
