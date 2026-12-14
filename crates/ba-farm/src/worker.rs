//! A worker dials one pinned home. The renderer sees verified scene bytes
//! and a closed numeric recipe, never control frames, requests or paths.
use crate::{
    CancellationToken, Hash, Id, Recipe, Unit,
    broker::Cohort,
    endpoint::Network,
    invite::Invite,
    link::{HEARTBEAT_MS, HELLO, Hello, LEASE_MS, Link},
    manifest::{Chunk, Manifest},
    random, sha256,
    store::Store,
    transfer::{Expected, MAX_IMAGE, MAX_SCENE, Scope, Traffic},
    trust::Trust,
    wire::{Kind, Message, Reason},
};
use anyhow::{Context, Result, bail, ensure};
use iroh::{Endpoint, EndpointId, endpoint::Connection};
use iroh_tickets::{Ticket, endpoint::EndpointTicket};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::time::{sleep_until, timeout};

/// Implemented by the local trusted launcher. It must kill and reap the
/// disposable child on cancellation, including when its future is dropped.
pub trait Renderer: Send + Sync + 'static {
    fn retire(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    /// A capability is not a credit until the installed backend renders a
    /// local reference under the exact same containment and admission.
    fn warmup(&self) -> impl Future<Output = Result<(), Reason>> + Send {
        std::future::ready(Ok(()))
    }
    fn contained(&self) -> bool {
        true
    }
    fn busy(&self) -> bool;
    fn render(
        &self,
        scene: Arc<[u8]>,
        recipe: Recipe,
        unit: Unit,
        stop: CancellationToken,
    ) -> impl Future<Output = Result<Vec<u8>, Reason>> + Send;
}

struct Status {
    conn: Option<Connection>,
    state: &'static str,
    reason: Option<&'static str>,
    leased: Vec<i32>,
    input: u64,
    hits: u64,
}

pub struct Worker<R> {
    net: Network,
    endpoint: Endpoint,
    trust: Mutex<Trust>,
    cohort: Cohort,
    cache: Store,
    renderer: R,
    status: Mutex<Status>,
}

pub struct Session(Link);

struct Work {
    scope: Scope,
    scene: Arc<[u8]>,
    recipe: Recipe,
    pins: Vec<Chunk>,
    traffic: Traffic,
}

impl<R: Renderer> Worker<R> {
    pub async fn bind(
        trust: Trust,
        net: Network,
        cache: PathBuf,
        cohort: Cohort,
        renderer: R,
    ) -> Result<Self> {
        ensure!(cohort.valid(), "unknown build");
        let endpoint = net.bind(trust.key()).await?;
        let cache = Store::open(&cache).await?;
        Ok(Self {
            net,
            endpoint,
            trust: Mutex::new(trust),
            cohort,
            renderer,
            cache,
            status: Mutex::new(Status {
                conn: None,
                state: "warming",
                reason: None,
                leased: vec![],
                input: 0,
                hits: 0,
            }),
        })
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn snapshot(&self) -> Value {
        let trust = self.trust.lock().unwrap();
        let s = self.status.lock().unwrap();
        let (path, rtt) = s
            .conn
            .as_ref()
            .map(crate::endpoint::path)
            .unwrap_or(("unknown", None));
        json!({"role":"worker","epoch":trust.epoch(),"workers":[{
            "id":self.id().to_string(),"cycles":self.cohort.device.backend(),
            "state":s.state,"reason":s.reason,"leased":s.leased,"path":path,
            "rtt_ms":rtt.map(|d|d.as_millis()),"rtt_us":rtt.map(|d|d.as_micros()),
            "cache_hit_bytes":s.hits,"input_bytes_sent":s.input
        }],"jobs":[]})
    }

    pub fn home(&self) -> Option<EndpointId> {
        self.trust.lock().unwrap().home().map(|addr| addr.id)
    }

    pub fn revoke(&self, id: &str) -> Result<bool> {
        let removed = self.trust.lock().unwrap().revoke(id)?;
        if removed && let Some(conn) = &self.status.lock().unwrap().conn {
            conn.close(2u32.into(), b"revoked");
        }
        Ok(removed)
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.endpoint.close().await;
        self.cache.close().await
    }

    /// Store the pinned ID before Pair. A lost acknowledgement can only
    /// resume the same authenticated home, never fall back to first use.
    pub async fn connect(&self, ticket: Option<&str>) -> Result<Session> {
        let (addr, message, pairing) = {
            let mut t = self.trust.lock().unwrap();
            if let Some(text) = ticket {
                let invite = Invite::decode(text, self.id())?;
                t.pin(invite.addr.clone())?;
                (
                    invite.addr,
                    Message::Pair {
                        invite_id: invite.id,
                        token: invite.token,
                    },
                    true,
                )
            } else {
                (
                    t.home().context("not paired")?,
                    Message::Resume {
                        client_nonce: random(),
                    },
                    false,
                )
            }
        };
        let peer = addr.id;
        let conn = self.net.connect(&self.endpoint, addr).await?;
        let mut hello = Hello::new(conn.clone(), true).await?;
        let (epoch, hints) = timeout(HELLO, async {
            hello.writer.send(&mut hello.send, &message).await?;
            match hello.reader.recv(&mut hello.recv).await?.1 {
                Message::Paired {
                    heartbeat_ms: HEARTBEAT_MS,
                    lease_ms: LEASE_MS,
                    route_hints,
                } if pairing => Ok((hello.reader.epoch(), route_hints)),
                Message::Welcome {
                    heartbeat_ms: HEARTBEAT_MS,
                    lease_ms: LEASE_MS,
                    route_hints,
                } if !pairing => Ok((hello.reader.epoch(), route_hints)),
                _ => bail!("pairing refused"),
            }
        })
        .await??;
        {
            let mut trust = self.trust.lock().unwrap();
            trust.paired(peer)?;
            if !hints.is_empty() {
                let ticket = EndpointTicket::decode_bytes(&hints)?;
                let mut addr = ticket.endpoint_addr().clone();
                ensure!(
                    addr.id == peer && addr.addrs.len() <= 16,
                    "invalid home hints"
                );
                addr.addrs.retain(|a| self.net.permitted(a));
                if !addr.is_empty() && trust.home().as_ref() != Some(&addr) {
                    trust.pin(addr)?;
                }
            }
        }
        let link = hello.finish(epoch);
        let Cohort {
            abi,
            profile,
            device,
        } = self.cohort;
        link.send(Message::Caps {
            abi,
            profile,
            device,
            caps_rev: 1,
            credit: 0,
        })
        .await?;
        self.status.lock().unwrap().conn = Some(conn);
        Ok(Session(link))
    }

    pub async fn serve(&self, mut session: Session) -> Result<()> {
        let result = self.pull(&mut session.0).await;
        self.renderer.retire().await;
        // Only the pinned, authenticated home can send this application
        // close. Transport failure alone must never erase persistent trust.
        if matches!(session.0.conn.close_reason(),
            Some(iroh::endpoint::ConnectionError::ApplicationClosed(c))
            if c.error_code == 2u32.into() && &c.reason[..] == b"revoked")
        {
            self.trust
                .lock()
                .unwrap()
                .revoke(&session.0.conn.remote_id().to_string())?;
        }
        let mut status = self.status.lock().unwrap();
        status.conn = None;
        status.leased.clear();
        status.state = if self.renderer.contained() {
            "warming"
        } else {
            "unavailable"
        };
        result
    }

    async fn pull(&self, link: &mut Link) -> Result<()> {
        if !self.renderer.contained() {
            link.send(Message::Error {
                reason: Reason::NoSandbox,
            })
            .await?;
            let _ = link.conn.closed().await;
            return Ok(());
        }
        let mut previous = None;
        let mut warmed = false;
        let mut pressure = tokio::time::interval(Duration::from_millis(250));
        loop {
            let mut busy = self.renderer.busy();
            if busy && warmed {
                self.renderer.retire().await;
                warmed = false;
            }
            if !busy && !warmed {
                {
                    let mut status = self.status.lock().unwrap();
                    status.state = "warming";
                    status.reason = None;
                    status.leased.clear();
                }
                let probe = tokio::select! {
                    _=link.conn.closed()=>bail!("connection lost during warmup"),
                    probe=self.renderer.warmup()=>probe,
                };
                match probe {
                    Ok(()) => warmed = true,
                    Err(Reason::LocalPriority) => busy = true,
                    Err(_) => {
                        {
                            let mut status = self.status.lock().unwrap();
                            status.state = "unavailable";
                            status.reason = Some("no_sandbox");
                        }
                        link.send(Message::Error {
                            reason: Reason::NoSandbox,
                        })
                        .await?;
                        let _ = link.conn.closed().await;
                        return Ok(());
                    }
                }
            }
            if previous != Some(busy) {
                previous = Some(busy);
                {
                    let mut status = self.status.lock().unwrap();
                    status.leased.clear();
                    status.state = if busy { "yielded" } else { "idle" };
                    status.reason = busy.then_some("local_priority");
                }
                link.send(Message::Ready {
                    lane: 0,
                    caps_rev: 1,
                    credit: u8::from(!busy),
                })
                .await?;
            }
            let msg = tokio::select! {
                _=pressure.tick()=>continue,
                msg=link.recv()=>msg?.1,
            };
            if let Message::Error {
                reason: Reason::AbiMismatch,
            } = msg
            {
                self.status.lock().unwrap().reason = Some("abi_mismatch");
                bail!("abi_mismatch");
            }
            let Message::Offer {
                run,
                offer,
                manifest_sha256,
                manifest_len,
                recipe_sha256,
                logical_bytes,
                expires_ms,
            } = msg
            else {
                bail!("expected offer")
            };
            ensure!(
                (1..=65536).contains(&manifest_len)
                    && (1..=MAX_SCENE as u64).contains(&logical_bytes)
                    && (1..=120_000).contains(&expires_ms),
                "oversize offer"
            );
            let scope = Scope {
                run,
                offer,
                attempt: None,
                ordinal: None,
            };
            if self.renderer.busy() {
                link.send(Message::Decline {
                    offer,
                    reason: Reason::LocalPriority,
                })
                .await?;
                expect_release(link, offer).await?;
            } else {
                self.status.lock().unwrap().state = "warming";
                let work = timeout(
                    Duration::from_millis(expires_ms.into()),
                    self.stage(
                        link,
                        scope,
                        manifest_sha256,
                        manifest_len,
                        recipe_sha256,
                        logical_bytes,
                    ),
                )
                .await??;
                if let Some(mut work) = work {
                    for chunk in &work.pins {
                        self.cache.pin(chunk).await?;
                    }
                    let result = async {
                        link.send(Message::Prepared {
                            offer,
                            manifest_sha256,
                            observed_profile: self.cohort.profile,
                        })
                        .await?;
                        self.leases(link, &mut work).await
                    }
                    .await;
                    for chunk in &work.pins {
                        self.cache.unpin(chunk).await?;
                    }
                    self.renderer.retire().await;
                    warmed = false;
                    result?;
                    self.cache.maintain().await?;
                } else {
                    expect_release(link, offer).await?;
                }
            }
            previous = None;
        }
    }

    async fn stage(
        &self,
        link: &mut Link,
        scope: Scope,
        digest: Hash,
        len: u64,
        recipe: Hash,
        logical: u64,
    ) -> Result<Option<Work>> {
        let offer = scope.offer;
        let mut traffic = Traffic::default();
        let seq = link
            .send(Message::Need {
                offer,
                kind: Kind::Manifest,
                indices: vec![0],
            })
            .await?;
        let table = traffic
            .receive(
                link,
                scope.at(Kind::Manifest, 0, seq),
                Expected::Descriptor(digest, Some(len)),
            )
            .await?;
        let manifest = Manifest::decode(&table)?;
        ensure!(
            manifest.len == logical
                && manifest.recipe_hash() == recipe
                && manifest.recipe.device == self.cohort.device
                && manifest.recipe.dimensions().is_some(),
            "incompatible manifest"
        );
        let mut scene = Vec::with_capacity(logical as usize);
        let mut hits = 0;
        for (i, chunk) in manifest.chunks.iter().enumerate() {
            if self.renderer.busy() {
                link.send(Message::Decline {
                    offer,
                    reason: Reason::LocalPriority,
                })
                .await?;
                return Ok(None);
            }
            let data = if let Some(data) = self.cache.get(chunk).await? {
                hits += chunk.len as u64;
                data
            } else {
                let index = i as u32;
                let seq = link
                    .send(Message::Need {
                        offer,
                        kind: Kind::Input,
                        indices: vec![index],
                    })
                    .await?;
                let bytes = traffic
                    .receive(
                        link,
                        scope.at(Kind::Input, index, seq),
                        Expected::Chunk(*chunk),
                    )
                    .await?;
                if self.cache.put(chunk, &bytes).await.is_err() {
                    self.status.lock().unwrap().reason = Some("cache_full");
                    link.send(Message::Decline {
                        offer,
                        reason: Reason::CacheFull,
                    })
                    .await?;
                    return Ok(None);
                }
                bytes
            };
            scene.extend_from_slice(&data);
        }
        manifest.verify(&scene)?;
        let mut status = self.status.lock().unwrap();
        status.input += traffic.input;
        status.hits += hits;
        Ok(Some(Work {
            scope,
            scene: scene.into(),
            recipe: manifest.recipe,
            pins: manifest.chunks,
            traffic,
        }))
    }

    async fn leases(&self, link: &mut Link, work: &mut Work) -> Result<()> {
        loop {
            let msg = link.recv().await?.1;
            let Message::Lease {
                run,
                offer,
                lane: 0,
                attempt,
                units,
                ttl_ms: LEASE_MS,
            } = msg
            else {
                match msg {
                    Message::Release { offer } if offer == work.scope.offer => return Ok(()),
                    Message::Cancel { run, attempt } if run == work.scope.run => {
                        stopped(link, attempt.unwrap_or(work.scope.offer)).await?;
                        bail!("cancelled")
                    }
                    _ => bail!("expected lease"),
                }
            };
            ensure!(
                run == work.scope.run
                    && offer == work.scope.offer
                    && (1..=64).contains(&units.len())
                    && units
                        .iter()
                        .all(|u| u.recipe_index == 0 && u.frame.unsigned_abs() <= 1_048_574)
                    && units
                        .windows(2)
                        .all(|pair| pair[0].ordinal.checked_add(1) == Some(pair[1].ordinal)),
                "invalid lease"
            );
            {
                let mut s = self.status.lock().unwrap();
                s.state = "rendering";
                s.leased = units.iter().map(|u| u.frame).collect();
            }
            link.send(Message::Started {
                attempt,
                profile: self.cohort.profile,
            })
            .await?;
            for unit in units {
                let start = Instant::now();
                let Some(png) = self.compute(link, work, attempt, unit).await? else {
                    expect_release(link, offer).await?;
                    return Ok(());
                };
                let ms = start.elapsed().as_millis() as u64;
                self.return_image(link, work, attempt, unit, png, ms)
                    .await?;
            }
        }
    }

    async fn compute(
        &self,
        link: &mut Link,
        work: &Work,
        attempt: Id,
        unit: Unit,
    ) -> Result<Option<Vec<u8>>> {
        if self.renderer.busy() {
            link.send(Message::Yield {
                attempt,
                reason: Reason::LocalPriority,
            })
            .await?;
            return Ok(None);
        }
        let stop = CancellationToken::new();
        let _abort = stop.clone().drop_guard();
        let mut render = std::pin::pin!(self.renderer.render(
            work.scene.clone(),
            work.recipe,
            unit,
            stop.clone()
        ));
        let mut pressure = tokio::time::interval(Duration::from_millis(250));
        let ttl = Duration::from_millis(u64::from(LEASE_MS) - 1000);
        let mut deadline = tokio::time::Instant::now() + ttl;
        let reason = loop {
            tokio::select! {
                biased;
                _=sleep_until(deadline)=>break Reason::Timeout,
                msg=link.recv()=>match msg {
                    Ok((_,Message::Renew{attempt:a,ttl_ms:LEASE_MS})) if a==attempt=>{
                        deadline=tokio::time::Instant::now()+ttl;
                    }
                    Ok((_,Message::Cancel{run,attempt:a})) if run==work.scope.run && a.is_none_or(|id|id==attempt)=>{
                        break Reason::Cancelled;
                    }
                    _=>break Reason::Invalid,
                },
                _=pressure.tick()=> {
                    if self.renderer.busy() {break Reason::LocalPriority;}
                }
                result=&mut render=>match result {
                    Ok(png)=>return Ok(Some(png)),
                    Err(Reason::LocalPriority)=>{
                        link.send(Message::Yield{attempt,reason:Reason::LocalPriority}).await?;
                        return Ok(None);
                    }
                    Err(reason)=>{
                        link.send(Message::Failed{attempt,reason}).await?;
                        return Ok(None);
                    }
                }
            }
        };
        stop.cancel();
        // Stopped means quiescent. On timeout the launcher drops/kills the
        // process tree and the connection closes without a positive ACK.
        let _ = timeout(Duration::from_secs(5), &mut render).await?;
        if matches!(reason, Reason::LocalPriority) {
            link.send(Message::Yield { attempt, reason }).await?;
            return Ok(None);
        }
        if matches!(reason, Reason::Cancelled) {
            stopped(link, attempt).await?;
        }
        bail!("lease stopped")
    }

    async fn return_image(
        &self,
        link: &mut Link,
        work: &mut Work,
        attempt: Id,
        unit: Unit,
        png: Vec<u8>,
        ms: u64,
    ) -> Result<()> {
        ensure!((1..=MAX_IMAGE).contains(&png.len()), "invalid return size");
        let [w, h] = work.recipe.dimensions().context("dimensions")?;
        let manifest = Manifest::from_bytes(&png, work.recipe)?;
        let table = manifest.encode()?;
        let ordinal = unit.ordinal;
        let scope = work.scope.result(attempt, ordinal);
        link.send(Message::Result {
            run: scope.run,
            attempt,
            ordinal,
            profile: self.cohort.profile,
            w,
            h,
            format: 1,
            len: manifest.len,
            sha256: manifest.sha256,
            chunk_table_root: sha256(&table),
            timing_ms: ms,
            warning_codes: vec![],
        })
        .await?;
        for n in 0..=manifest.chunks.len() {
            let (seq, msg) = feedback(link, attempt).await?;
            let Message::Receive {
                attempt: a,
                ordinal: i,
                kind,
                indices,
            } = msg
            else {
                bail!("expected credit")
            };
            ensure!(
                a == attempt && i == ordinal && indices.len() == 1,
                "wrong credit"
            );
            let index = indices[0];
            let data = match kind {
                Kind::Table if n == 0 && index == 0 => table.as_slice(),
                Kind::Output if n == index as usize + 1 => manifest.chunk(index, &png)?,
                _ => bail!("unsolicited request"),
            };
            work.traffic
                .send(link, scope.at(kind, index, seq), data)
                .await?;
        }
        ensure!(
            matches!(feedback(link,attempt).await?.1,
            Message::Committed{attempt:a,ordinal:i,sha256} if a==attempt && i==ordinal && sha256==manifest.sha256),
            "missing receipt"
        );
        Ok(())
    }
}

async fn feedback(link: &mut Link, attempt: Id) -> Result<(u64, Message)> {
    loop {
        match link.recv().await? {
            (
                _,
                Message::Renew {
                    attempt: a,
                    ttl_ms: LEASE_MS,
                },
            ) if a == attempt => continue,
            (_, Message::Cancel { .. }) => {
                stopped(link, attempt).await?;
                bail!("cancelled");
            }
            msg => return Ok(msg),
        }
    }
}

async fn stopped(link: &Link, attempt: Id) -> Result<()> {
    link.send(Message::Stopped {
        attempt,
        reason: Reason::Cancelled,
    })
    .await?;
    Ok(())
}

async fn expect_release(link: &mut Link, offer: Id) -> Result<()> {
    loop {
        match link.recv().await?.1 {
            Message::Release { offer: id } if id == offer => return Ok(()),
            Message::Renew { .. } => continue,
            _ => bail!("expected release"),
        }
    }
}
