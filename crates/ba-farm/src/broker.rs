//! The home broker is the only authority over a run. The trust record, peer
//! epochs, scheduling transitions and the final durable receipt share a fence.
//! No application-visible task or destination crosses this boundary.
use crate::{
    CancellationToken, Device, Hash, Id, Unit,
    invite::Invite,
    journal::{Journal, Receipt},
    leases::{Lease, Owner},
    manifest::Manifest,
    png, random,
    scheduler::Scheduler,
    sha256,
    transfer::{MAX_IMAGE, MAX_SCENE},
    trust::Trust,
};
use anyhow::{Context, Result, bail, ensure};
use ba_protocol::farm::RunSpec;
use iroh::{EndpointAddr, EndpointId, endpoint::Connection};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore};

/// A release/build fence and a separately certified render cohort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cohort {
    pub abi: Hash,
    pub profile: Hash,
    pub device: Device,
}

impl Cohort {
    pub fn valid(&self) -> bool {
        self.abi != [0; 32] && self.profile != [0; 32]
    }
}

const LOCAL: Owner = Owner::HOME;
const MAX_RUNS: usize = 16;
const MAX_PEERS: usize = 32;
const HISTORY: usize = 8;

pub(crate) struct Bundle {
    pub scene: Vec<u8>,
    pub manifest: Manifest,
    pub descriptor: Vec<u8>,
    pub digest: Hash,
}

pub(crate) struct Run {
    pub id: Id,
    pub generation: Id,
    pub spec: RunSpec,
    pub bundle: Arc<Bundle>,
    pub scheduler: Scheduler,
    pub cancel: CancellationToken,
    pub declined: BTreeSet<Hash>,
    pub input: u64,
    pub hits: u64,
    pub output: u64,
    pub relay: Arc<std::sync::atomic::AtomicU64>,
    journal: Journal,
    receipts: VecDeque<(u32, u64)>,
    local_count: u32,
    contributors: BTreeMap<Hash, u32>,
}

impl Run {
    fn unit(&self, ordinal: u32) -> Unit {
        Unit {
            ordinal,
            frame: self.spec.frames[ordinal as usize],
            recipe_index: 0,
        }
    }

    fn summary(&self) -> Value {
        let lanes: Vec<_> = self
            .contributors
            .iter()
            .map(|(peer, count)| {
                json!({
                    "id":hex::encode(peer),"verified":count
                })
            })
            .collect();
        json!({
            "session":self.spec.session, "job":self.spec.job,
            "stage":if self.scheduler.complete() {"complete"} else if self.cancel.is_cancelled() {"cancelled"} else {"render"},
            "verified":self.scheduler.verified(), "total":self.spec.frames.len(),
            "in_flight":self.scheduler.in_flight(), "retries":self.scheduler.retries(),
            "input_bytes_sent":self.input, "cache_hit_bytes":self.hits,
            "output_bytes":self.output, "eta_s":self.scheduler.eta_s(),
            "relay_bytes":self.relay.load(std::sync::atomic::Ordering::Relaxed),
            "home_frames":self.local_count,"lanes":lanes,
        })
    }
}

pub(crate) struct Peer {
    pub owner: Owner,
    pub conn: Connection,
    pub cohort: Cohort,
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub leased: Vec<i32>,
    pub hits: u64,
    pub input: u64,
    pub last_scene: Option<Hash>,
}

pub(crate) struct State {
    pub trust: Trust,
    pub peers: BTreeMap<EndpointId, Peer>,
    pub handshakes: BTreeSet<EndpointId>,
    pub runs: BTreeMap<Id, Run>,
    pub order: VecDeque<Id>,
    pub history: VecDeque<Value>,
    pub reason: Option<&'static str>,
}

type CheckGrant = dyn Fn(&str, Id) -> bool + Send + Sync;
type Decode = dyn Fn(&[u8], [u32; 2]) -> Result<Vec<u8>> + Send + Sync;

pub(crate) struct Shared {
    state: Mutex<State>,
    dir: PathBuf,
    pub cohorts: Vec<Cohort>,
    pub changed: Notify,
    pub handshakes: Semaphore,
    pub check: Box<CheckGrant>,
    decode: Box<Decode>,
}

#[derive(Clone)]
pub struct Home(pub(crate) Arc<Shared>);

impl Home {
    pub fn new(trust: Trust, dir: PathBuf, cohorts: Vec<Cohort>) -> Result<Self> {
        ensure!(
            !cohorts.is_empty() && cohorts.iter().all(Cohort::valid),
            "unknown build"
        );
        Ok(Self(Arc::new(Shared {
            state: Mutex::new(State {
                trust,
                peers: BTreeMap::new(),
                handshakes: BTreeSet::new(),
                runs: BTreeMap::new(),
                order: VecDeque::new(),
                history: VecDeque::new(),
                reason: None,
            }),
            dir,
            cohorts,
            changed: Notify::new(),
            handshakes: Semaphore::new(MAX_PEERS),
            check: Box::new(|_, _| true),
            decode: Box::new(png::canonical),
        })))
    }

    /// Install the supervisor's generation lookup before registering the endpoint.
    pub fn with_generation_check(
        mut self,
        check: impl Fn(&str, Id) -> bool + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .check = Box::new(check);
        self
    }

    /// The installed daemon uses a disposable decoder, separate from Blender.
    pub fn with_decoder(
        mut self,
        decode: impl Fn(&[u8], [u32; 2]) -> Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .decode = Box::new(decode);
        self
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("farm authority poisoned")
    }

    pub fn active(&self) -> bool {
        self.lock().trust.active()
    }

    /// Removing the last grant closes the endpoint immediately, but the
    /// owning actor can still finish reissued frames on its local lane.
    pub async fn drain(&self) {
        loop {
            let changed = self.0.changed.notified();
            if self.lock().runs.is_empty() {
                break;
            }
            changed.await;
        }
    }
    pub fn id(&self) -> EndpointId {
        self.lock().trust.id()
    }

    pub fn host(
        &self,
        worker: EndpointId,
        generation: Id,
        addr: EndpointAddr,
    ) -> Result<Option<Invite>> {
        let mut s = self.lock();
        ensure!(
            addr.id == s.trust.id() && worker != addr.id,
            "invalid endpoint"
        );
        let invite = s.trust.host(worker, generation, addr)?;
        self.0.changed.notify_waiters();
        Ok(invite)
    }

    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut s = self.lock();
        if !s.trust.revoke(id)? {
            return Ok(false);
        }
        let removed: Vec<_> = s
            .peers
            .keys()
            .copied()
            .filter(|id| !s.trust.admitted(*id))
            .collect();
        for id in removed {
            if let Some(p) = s.peers.remove(&id) {
                for run in s.runs.values_mut() {
                    run.scheduler.release(p.owner);
                }
                p.conn.close(2u32.into(), b"revoked");
            }
        }
        self.0.changed.notify_waiters();
        Ok(true)
    }

    pub fn local_only(&self, reason: &str) {
        self.lock().reason = Some(match reason {
            "asset_outside_root" => "asset_outside_root",
            "abi_mismatch" => "abi_mismatch",
            "local_priority" => "local_priority",
            "no_sandbox" => "no_sandbox",
            "cache_full" => "cache_full",
            "relay_budget" => "relay_budget",
            _ => "local_only",
        });
    }

    pub fn snapshot(&self) -> Value {
        let s = self.lock();
        let mut workers =
            vec![json!({"id":"home","state":if s.runs.is_empty(){"idle"}else{"rendering"}})];
        for (id, p) in &s.peers {
            let (path, rtt_ms) = crate::endpoint::path(&p.conn);
            workers.push(json!({
                "id":id.to_string(), "state":p.state, "cycles":p.cohort.device.backend(),
                "path":path,"rtt_ms":rtt_ms, "reason":p.reason, "leased":p.leased,
                "cache_hit_bytes":p.hits, "input_bytes_sent":p.input
            }));
        }
        for id in s.trust.peers() {
            if !s.peers.contains_key(&id) {
                workers.push(json!({"id":id.to_string(),"state":"offline"}));
            }
        }
        let jobs: Vec<_> = s
            .runs
            .values()
            .map(Run::summary)
            .chain(s.history.iter().cloned())
            .take(MAX_RUNS)
            .collect();
        json!({"role":"home","epoch":s.trust.epoch(),"workers":workers,"jobs":jobs,"reason":s.reason})
    }

    /// The supervisor rechecks the persisted logical ID even for an existing
    /// connection. A destroyed session name never reactivates its old grant.
    pub(crate) fn allowed(&self, s: &State, id: EndpointId, owner: Owner, run: &Run) -> bool {
        !run.cancel.is_cancelled()
            && s.peers.get(&id).is_some_and(|p| {
                p.owner == owner
                    && p.cohort.device == run.spec.recipe.device
                    && self.0.cohorts.contains(&p.cohort)
                    && p.conn.close_reason().is_none()
            })
            && s.trust.allowed(id, run.generation)
            && (self.0.check)(&run.spec.session, run.generation)
    }

    pub fn ready(&self, generation: Id, device: Device) -> bool {
        let s = self.lock();
        s.peers.iter().any(|(id, p)| {
            p.state == "idle"
                && p.cohort.device == device
                && self.0.cohorts.contains(&p.cohort)
                && s.trust.allowed(*id, generation)
                && p.conn.close_reason().is_none()
        })
    }

    /// None is the sole pre-dispatch fallback. Once a run exists, a failure
    /// cannot be hidden by retrying an entire public invocation locally.
    pub fn start(
        &self,
        spec: RunSpec,
        generation: Id,
        scene: Vec<u8>,
    ) -> Result<Option<RunHandle>> {
        ensure!(
            spec.recipe.dimensions().is_some()
                && (1..=100_000).contains(&spec.frames.len())
                && spec
                    .frames
                    .iter()
                    .all(|frame| frame.unsigned_abs() <= 1_048_574)
                && (1..=MAX_SCENE).contains(&scene.len()),
            "invalid run"
        );
        if !(self.0.check)(&spec.session, generation) || !self.ready(generation, spec.recipe.device)
        {
            return Ok(None);
        }
        let manifest = Manifest::from_bytes(&scene, spec.recipe)?;
        let descriptor = manifest.encode()?;
        let digest = sha256(&descriptor);
        let id = random();
        let mut scheduler = Scheduler::new(&spec.frames, spec.chunk_size)?;
        let mut s = self.lock();
        ensure!(
            s.runs.len() < MAX_RUNS && !s.runs.contains_key(&id),
            "farm saturated"
        );
        let ready = s.peers.len() + 1;
        let first = scheduler
            .pull(LOCAL, ready, Instant::now())
            .context("empty run")?;
        let journal = Journal::create(&self.0.dir, id, generation, digest, manifest.recipe_hash())?;
        s.runs.insert(
            id,
            Run {
                id,
                generation,
                spec,
                scheduler,
                journal,
                receipts: VecDeque::new(),
                bundle: Arc::new(Bundle {
                    scene,
                    manifest,
                    descriptor,
                    digest,
                }),
                cancel: CancellationToken::new(),
                declined: BTreeSet::new(),
                input: 0,
                hits: 0,
                output: 0,
                contributors: BTreeMap::new(),
                relay: Default::default(),
                local_count: 0,
            },
        );
        s.order.push_back(id);
        s.reason = None;
        self.0.changed.notify_waiters();
        Ok(Some(RunHandle {
            home: self.clone(),
            id,
            local: queue(first),
            delivered: 0,
        }))
    }

    pub(crate) fn disconnect(&self, id: EndpointId, owner: Owner) {
        let mut s = self.lock();
        if s.peers.get(&id).is_some_and(|p| p.owner == owner) {
            s.peers.remove(&id);
            for run in s.runs.values_mut() {
                run.scheduler.release(owner);
            }
        }
        self.0.changed.notify_waiters();
    }

    /// The CPU decoder and disk sync run outside the QUIC reader. Recheck
    /// authority *after* decoding under the same lock used for revoke/cancel.
    pub(crate) async fn commit(
        &self,
        run: Id,
        owner: Owner,
        attempt: Id,
        unit: Unit,
        bytes: Vec<u8>,
        elapsed_ms: u64,
    ) -> Result<Hash> {
        ensure!(
            (1..=MAX_IMAGE).contains(&bytes.len()),
            "invalid image length"
        );
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let dimensions = {
                let s = this.lock();
                let r = s.runs.get(&run).context("run closed")?;
                ensure!(
                    r.scheduler
                        .current(owner, attempt, unit.ordinal, Instant::now())
                        && unit == r.unit(unit.ordinal),
                    "stale result"
                );
                r.spec
                    .recipe
                    .dimensions()
                    .context("invalid image dimensions")?
            };
            let digest = sha256(&bytes);
            let image = (this.0.decode)(&bytes, dimensions)?;
            let stored = sha256(&image);
            let mut s = this.lock();
            let r = s.runs.get(&run).context("run closed")?;
            if owner != LOCAL {
                let id = EndpointId::from_bytes(&owner.peer)?;
                ensure!(this.allowed(&s, id, owner, r), "grant closed");
            }
            let r = s.runs.get_mut(&run).context("run closed")?;
            let now = Instant::now();
            ensure!(
                !r.cancel.is_cancelled()
                    && (this.0.check)(&r.spec.session, r.generation)
                    && r.scheduler.current(owner, attempt, unit.ordinal, now),
                "stale receipt"
            );
            r.journal.commit(
                Receipt {
                    peer: owner.peer,
                    epoch: owner.epoch,
                    attempt,
                    ordinal: unit.ordinal,
                    frame: unit.frame,
                    sha256: stored,
                },
                &image,
            )?;
            if r.scheduler
                .commit(owner, attempt, unit.ordinal, digest, elapsed_ms, now)?
            {
                r.receipts.push_back((unit.ordinal, elapsed_ms));
                if owner == LOCAL {
                    r.local_count += 1;
                } else {
                    *r.contributors.entry(owner.peer).or_default() += 1;
                }
            }
            this.0.changed.notify_waiters();
            Ok(digest)
        })
        .await?
    }
}

fn queue(lease: Lease) -> VecDeque<(Id, Unit)> {
    lease
        .units
        .into_iter()
        .map(|u| (lease.attempt, u))
        .collect()
}

pub enum Event {
    Render {
        attempt: Id,
        unit: Unit,
    },
    Verified {
        unit: Unit,
        png: Vec<u8>,
        elapsed_ms: u64,
        done: u32,
    },
    Complete,
}

/// RAII run authority, owned only by the originating process's local channel.
pub struct RunHandle {
    home: Home,
    id: Id,
    local: VecDeque<(Id, Unit)>,
    delivered: u32,
}

impl RunHandle {
    pub fn id(&self) -> Id {
        self.id
    }

    pub fn cancel(&self) {
        self.home.cancel(self.id);
    }

    pub fn renew(&self, attempt: Id) -> bool {
        self.home
            .lock()
            .runs
            .get_mut(&self.id)
            .is_some_and(|r| r.scheduler.renew(LOCAL, attempt, Instant::now()))
    }

    pub async fn rendered(
        &self,
        attempt: Id,
        unit: Unit,
        png: Vec<u8>,
        elapsed_ms: u64,
    ) -> Result<()> {
        self.home
            .commit(self.id, LOCAL, attempt, unit, png, elapsed_ms)
            .await?;
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Event> {
        loop {
            let changed = self.home.0.changed.notified();
            {
                let mut s = self.home.lock();
                let ready = s.peers.len() + 1;
                let r = s.runs.get_mut(&self.id).context("run closed")?;
                ensure!(!r.cancel.is_cancelled(), "cancelled");
                ensure!(
                    (self.home.0.check)(&r.spec.session, r.generation),
                    "generation closed"
                );
                let now = Instant::now();
                r.scheduler.expire(now);
                if let Some((n, elapsed_ms)) = r.receipts.pop_front() {
                    let png = r.journal.read(n)?;
                    self.delivered += 1;
                    return Ok(Event::Verified {
                        unit: r.unit(n),
                        png,
                        elapsed_ms,
                        done: self.delivered,
                    });
                }
                if r.scheduler.complete() {
                    return Ok(Event::Complete);
                }
                if r.scheduler.failed() {
                    bail!("attempt limit exceeded");
                }
                if self.local.is_empty()
                    && let Some(lease) = r.scheduler.pull(LOCAL, ready, now)
                {
                    self.local = queue(lease);
                }
                if let Some((attempt, unit)) = self.local.pop_front() {
                    ensure!(
                        r.scheduler.current(LOCAL, attempt, unit.ordinal, now),
                        "expired local attempt"
                    );
                    return Ok(Event::Render { attempt, unit });
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), changed).await;
        }
    }
}

impl Home {
    pub fn cancel(&self, id: Id) {
        if let Some(r) = self.lock().runs.get_mut(&id) {
            r.cancel.cancel();
            r.scheduler.cancel();
        }
        self.0.changed.notify_waiters();
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        let mut s = self.home.lock();
        if let Some(r) = s.runs.remove(&self.id) {
            s.order.retain(|id| id != &self.id);
            if !r.scheduler.complete() {
                r.cancel.cancel();
            }
            s.history.push_front(r.summary());
            s.history.truncate(HISTORY);
            drop(s);
            self.home.0.changed.notify_waiters();
            let _ = r.journal.cleanup();
        }
    }
}
