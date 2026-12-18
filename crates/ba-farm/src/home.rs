//! Home side of baku/render/1. Offers name one sealed bundle; even an
//! authenticated peer cannot enumerate or fetch the store by content hash.
use crate::{
    CancellationToken, Hash, Id, Unit,
    broker::{Bundle, Cohort, Home, Invalid, Peer, PeerLink, State},
    endpoint::{ALPN, Network},
    leases::{Lease, Owner},
    link::{BEAT, HEARTBEAT_MS, HELLO, Hello, LEASE_MS, Link},
    manifest::Manifest,
    random,
    transfer::{Expected, MAX_IMAGE, Scope, Traffic},
    wire::{Kind, Message, Reason},
};
use anyhow::{Context, Result, bail, ensure};
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_tickets::{Ticket, endpoint::EndpointTicket};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::time::timeout;

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub mod testing;

pub struct Server {
    router: Router,
    network: Network,
}

impl Server {
    pub fn endpoint(&self) -> iroh::Endpoint {
        self.router.endpoint().clone()
    }
    /// Persist the original ephemeral port so previously issued direct hints
    /// continue to work after a login restart without publishing to DNS.
    pub fn port(&self) -> Result<u16> {
        self.router
            .endpoint()
            .bound_sockets()
            .into_iter()
            .find(|s| s.is_ipv4())
            .map(|s| s.port())
            .context("no IPv4 transport")
    }
    pub fn address(&self) -> Result<EndpointAddr> {
        self.network.address(self.router.endpoint())
    }
    pub async fn shutdown(self) -> Result<()> {
        self.router.shutdown().await?;
        Ok(())
    }
}

struct Handler {
    home: Home,
    network: Network,
    endpoint: iroh::Endpoint,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Render")
    }
}

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let peer = conn.remote_id();
        let Ok(permit) = self.home.0.handshakes.try_acquire() else {
            return Ok(());
        };
        {
            let mut s = self.home.lock();
            if !(s.trust.admitted(peer) || s.trust.pending(peer)) {
                conn.close(2u32.into(), b"denied");
                return Ok(());
            }
            if !s.handshakes.insert(peer) {
                return Ok(());
            }
        }
        let hints = self
            .network
            .address(&self.endpoint)
            .ok()
            .map(|addr| EndpointTicket::new(addr).encode_bytes())
            .filter(|bytes| bytes.len() <= crate::wire::MAX_ROUTE_HINTS)
            .unwrap_or_default();
        let result = timeout(HELLO, self.home.handshake(conn.clone(), hints)).await;
        self.home.lock().handshakes.remove(&peer);
        drop(permit);
        let Ok(Ok((mut link, owner, cohort))) = result else {
            conn.close(1u32.into(), b"handshake");
            return Ok(());
        };
        // Failure in one untrusted conversation fences that peer's attempts.
        // No peer-supplied error string reaches an operator or the task log.
        let _ = self.home.conversation(&mut link, owner, cohort).await;
        self.home.disconnect(peer, owner);
        Ok(())
    }
}

struct Offer {
    calibrate: bool,
    source: Hash,
    relay: Arc<std::sync::atomic::AtomicU64>,
    scope: Scope,
    bundle: Arc<Bundle>,
    cancel: CancellationToken,
    owner: Owner,
    peer: EndpointId,
    profile: Hash,
}

impl Home {
    pub async fn listen(&self, network: Network) -> Result<Server> {
        self.listen_on(network, 0).await
    }

    pub async fn listen_on(&self, network: Network, port: u16) -> Result<Server> {
        self.listen_with(network, port, |router| router).await
    }

    pub async fn listen_with(
        &self,
        network: Network,
        port: u16,
        register: impl FnOnce(iroh::protocol::RouterBuilder) -> iroh::protocol::RouterBuilder,
    ) -> Result<Server> {
        let key = self.lock().trust.key();
        let ep = network.bind_on(key, port).await?;
        let handler = Handler {
            home: self.clone(),
            network,
            endpoint: ep.clone(),
        };
        let router = register(Router::builder(ep).accept(ALPN, handler)).spawn();
        Ok(Server { router, network })
    }

    async fn handshake(
        &self,
        conn: Connection,
        route_hints: Vec<u8>,
    ) -> Result<(Link, Owner, Cohort)> {
        let peer = conn.remote_id();
        let mut hello = Hello::new(conn.clone(), false).await?;
        let (_, message) = hello.reader.recv(&mut hello.recv).await?;
        let epoch = u64::from_be_bytes(random()).max(1);
        let owner = Owner {
            peer: *peer.as_bytes(),
            epoch,
        };
        let reply = self.authenticate(peer, message, route_hints)?;
        hello.writer.set_epoch(epoch);
        hello.writer.send(&mut hello.send, &reply).await?;
        let mut link = hello.finish(epoch);
        let Message::Caps {
            abi,
            profile,
            device,
            caps_rev: 1,
            credit: 0..=1,
        } = link.recv().await?.1
        else {
            bail!("expected capabilities")
        };
        let cohort = Cohort {
            abi,
            profile,
            device,
        };
        if self.register(peer, owner, cohort, PeerLink::Quic(conn))? {
            return Ok((link, owner, cohort));
        }
        link.send(Message::Error {
            reason: Reason::AbiMismatch,
        })
        .await?;
        bail!("abi_mismatch")
    }

    fn authenticate(
        &self,
        peer: EndpointId,
        message: Message,
        route_hints: Vec<u8>,
    ) -> Result<Message> {
        let mut s = self.lock();
        Ok(match message {
            Message::Pair { invite_id, token } => {
                s.trust.redeem(peer, invite_id, token)?;
                Message::Paired {
                    heartbeat_ms: HEARTBEAT_MS,
                    lease_ms: LEASE_MS,
                    route_hints,
                }
            }
            Message::Resume { .. } if s.trust.admitted(peer) => Message::Welcome {
                heartbeat_ms: HEARTBEAT_MS,
                lease_ms: LEASE_MS,
                route_hints,
            },
            _ => bail!("no grant"),
        })
    }

    fn register(
        &self,
        peer: EndpointId,
        owner: Owner,
        cohort: Cohort,
        conn: PeerLink,
    ) -> Result<bool> {
        let mut s = self.lock();
        ensure!(s.trust.admitted(peer), "revoked");
        if !cohort.valid()
            || !self
                .0
                .cohorts
                .iter()
                .any(|ours| self.matches(cohort, ours.device))
        {
            s.reason = Some("abi_mismatch");
            return Ok(false);
        }
        if let Some(old) = s.peers.remove(&peer) {
            old.conn.close(1, b"replaced");
            for r in s.runs.values_mut() {
                r.release(old.owner);
            }
        }
        s.peers.insert(
            peer,
            Peer {
                owner,
                conn,
                cohort,
                state: "warming",
                reason: None,
                leased: vec![],
                hits: 0,
                input: 0,
                last_scene: None,
            },
        );
        Ok(true)
    }

    fn select(&self, peer: EndpointId, owner: Owner, cohort: Cohort) -> Result<Option<Offer>> {
        let mut s = self.lock();
        let lane = s.peers.get(&peer).context("fenced connection")?;
        ensure!(
            lane.owner == owner && lane.cohort == cohort,
            "fenced connection"
        );
        if lane.state != "idle" {
            return Ok(None);
        }
        // Advance past each selected logical session. Staging reserves no
        // units, so a cold or stalled worker never holds back the local lane.
        for _ in 0..s.order.len() {
            let id = s.order.pop_front().context("missing run")?;
            s.order.push_back(id);
            let r = &s.runs[&id];
            if !r.scheduler.can_delegate()
                || r.remote_expired(self.now())
                || r.declined.contains(&owner.peer)
                || !self.allowed(&s, peer, owner, r)
            {
                continue;
            }
            // Conservative cold estimate. No global inventory exchange:
            // only a peer that proved the previous bundle prepared gets
            // a warm allowance. Keep relay overhead out of direct rates.
            let lane = &s.peers[&peer];
            let (path, rtt) = lane.conn.path();
            let relay = path != "direct";
            let missing = if lane.last_scene == Some(r.bundle.manifest.sha256) {
                0
            } else {
                r.bundle.manifest.len
            };
            let rate = if relay { 4 << 20 } else { 64 << 20 };
            let first = r.scheduler.lane_estimate_s(owner, 1, missing, rate)
                + 3.0 * rtt.unwrap_or_default().as_secs_f64();
            let local = (r.scheduler.pending() + r.scheduler.in_flight()) as f64
                * r.scheduler.frame_seconds(Some(Owner::HOME));
            // A remote-first unit was explicitly requested on a worker; its
            // bounded wait, not this estimate, decides when home takes it.
            if !r.remote_first() && first > local {
                let run = s.runs.get_mut(&id).expect("active run");
                run.refusal.get_or_insert_with(|| serde_json::json!({
                    "reason":"transfer_slower_than_local", "worker":peer.to_string(),
                    "missing_bytes":missing, "estimated_worker_s":first, "remaining_local_s":local
                }));
                continue;
            }
            // Calibration compares a worker's first unit with home's. A
            // remote-first run has no home reference: the caller accepted any
            // profile the home's own compatibility policy admits, unmeasured.
            let offer = Offer {
                calibrate: !r.remote_first()
                    && !self.exact(cohort, r.spec.recipe.device)
                    && r.spec.calibration != ba_protocol::farm::Calibration::Off,
                source: r.bundle.digest,
                relay: r.relay.clone(),
                scope: Scope {
                    run: r.id,
                    offer: random(),
                    attempt: None,
                    ordinal: None,
                },
                bundle: r.bundle.for_device(cohort.device)?,
                cancel: r.cancel.clone(),
                owner,
                peer,
                profile: cohort.profile,
            };
            let p = s.peers.get_mut(&peer).context("fenced")?;
            p.state = "warming";
            p.reason = None;
            return Ok(Some(offer));
        }
        Ok(None)
    }

    async fn conversation(&self, link: &mut Link, owner: Owner, cohort: Cohort) -> Result<()> {
        let peer = link.conn.remote_id();
        let mut ready = None;
        loop {
            let changed = self.0.changed.notified();
            if ready == Some(true)
                && let Some(offer) = self.select(peer, owner, cohort)?
            {
                let work = self.offer(link, &offer);
                let cancelled = offer.cancel.clone();
                let stopped = tokio::select! {
                    biased;
                    _=cancelled.cancelled()=>true,
                    res=work=>{res?;false}
                };
                if stopped {
                    // Fence first. Don't reuse a stream possibly in the middle of
                    // a credit exchange. A new Resume has a fresh epoch.
                    let _ = link
                        .send(Message::Cancel {
                            run: offer.scope.run,
                            attempt: None,
                        })
                        .await;
                    let _ = timeout(Duration::from_secs(5), async {
                        while let Ok((_, m)) = link.recv().await {
                            if matches!(m, Message::Stopped { .. }) {
                                break;
                            }
                        }
                    })
                    .await;
                    return Ok(());
                }
                link.send(Message::Release {
                    offer: offer.scope.offer,
                })
                .await?;
                if let Some(p) = self
                    .lock()
                    .peers
                    .get_mut(&peer)
                    .filter(|p| p.owner == owner)
                {
                    p.state = "warming";
                    p.leased.clear();
                }
                ready = None;
                continue;
            }
            let message = tokio::select! {
                _=changed=>continue,
                msg=link.recv()=>msg?.1,
            };
            if let Message::Error {
                reason: reason @ (Reason::NoSandbox | Reason::CacheFull),
            } = message
            {
                let mut s = self.lock();
                let p = s
                    .peers
                    .get_mut(&peer)
                    .filter(|p| p.owner == owner)
                    .context("fenced")?;
                p.state = "unavailable";
                p.reason = Some(if reason == Reason::CacheFull {
                    "cache_full"
                } else {
                    "no_sandbox"
                });
                return Ok(());
            }
            let Message::Ready {
                lane: 0,
                caps_rev: 1,
                credit: credit @ 0..=1,
            } = message
            else {
                bail!("expected ready")
            };
            ready = Some(credit == 1);
            self.credit(peer, owner, credit == 1)?;
        }
    }

    fn credit(&self, peer: EndpointId, owner: Owner, ready: bool) -> Result<()> {
        let mut s = self.lock();
        let p = s
            .peers
            .get_mut(&peer)
            .filter(|p| p.owner == owner)
            .context("fenced")?;
        p.leased.clear();
        p.state = if ready { "idle" } else { "yielded" };
        p.reason = (!ready).then_some("local_priority");
        self.0.changed.notify_waiters();
        Ok(())
    }

    fn authorize(&self, s: &State, o: &Offer) -> Result<()> {
        let r = s.runs.get(&o.scope.run).context("run closed")?;
        ensure!(
            self.allowed(s, o.peer, o.owner, r)
                && r.bundle.digest == o.source
                && r.bundle.manifest.sha256 == o.bundle.manifest.sha256
                && s.peers[&o.peer].cohort.device == o.bundle.manifest.recipe.device,
            "unauthorized"
        );
        Ok(())
    }

    async fn offer(&self, link: &mut Link, o: &Offer) -> Result<()> {
        let Scope { run, offer, .. } = o.scope;
        let bundle = &o.bundle;
        self.authorize(&self.lock(), o)?;
        link.send(Message::Offer {
            run,
            offer,
            manifest_sha256: bundle.digest,
            manifest_len: bundle.descriptor.len() as u64,
            recipe_sha256: bundle.manifest.recipe_hash(),
            logical_bytes: bundle.manifest.len,
            expires_ms: crate::transfer::staging_ms(bundle.manifest.len),
        })
        .await?;
        let mut traffic = Traffic {
            relay_bytes: o.relay.clone(),
            ..Default::default()
        };
        if !timeout(
            Duration::from_millis(crate::transfer::staging_ms(bundle.manifest.len).into()),
            self.prepare(link, o, &mut traffic),
        )
        .await??
        {
            return Ok(());
        }
        if o.calibrate {
            // The home always renders ordinal zero. Keep its immutable
            // receipt as the reference for the candidate profile's first unit.
            loop {
                let changed = self.0.changed.notified();
                {
                    let state = self.lock();
                    let Some(r) = state.runs.get(&run) else {
                        return Ok(());
                    };
                    self.authorize(&state, o)?;
                    if r.local_count > 0 {
                        break;
                    }
                }
                tokio::select! {
                    _ = changed => (),
                    _ = link.conn.closed() => bail!("peer disconnected before calibration"),
                }
            }
        }
        loop {
            let Some(lease) = self.take(o)? else {
                return Ok(());
            };
            link.send(Message::Lease {
                run,
                offer,
                lane: 0,
                attempt: lease.attempt,
                units: lease.units.clone(),
                ttl_ms: LEASE_MS,
            })
            .await?;
            let started = timeout(Duration::from_secs(15), link.recv()).await??.1;
            match started {
                Message::Started { attempt, profile }
                    if attempt == lease.attempt && profile == o.profile => {}
                Message::Yield { attempt, reason } | Message::Failed { attempt, reason }
                    if attempt == lease.attempt =>
                {
                    self.release(o, reason);
                    return Ok(());
                }
                _ => bail!("expected start"),
            }
            for unit in &lease.units {
                if !self
                    .receive_frame(link, o, lease.attempt, *unit, &mut traffic)
                    .await?
                {
                    return Ok(());
                }
            }
            let mut s = self.lock();
            if let Some(p) = s.peers.get_mut(&o.peer) {
                p.leased.clear();
            }
            // A new offer gives another waiting run an opportunity. A batch keeps
            // its one worker, and that worker's prepared lane, until it finishes.
            let batch = s.runs.get(&run).is_some_and(|r| r.remote_only());
            if s.order.len() > 1 && !batch {
                return Ok(());
            }
        }
    }

    fn take(&self, o: &Offer) -> Result<Option<Lease>> {
        let mut s = self.lock();
        if !s.runs.contains_key(&o.scope.run) {
            return Ok(None);
        }
        self.authorize(&s, o)?;
        let r = s.runs.get(&o.scope.run).context("run closed")?;
        // A batch has exactly one lane: its bound worker, and no home.
        let lanes = if r.remote_only() {
            1
        } else {
            s.peers.len() + 1
        };
        let r = s.runs.get_mut(&o.scope.run).context("run closed")?;
        let lease = r.pull(
            o.owner,
            o.bundle.manifest.recipe.device,
            o.calibrate,
            lanes,
            self.now(),
        )?;
        let probing = r.probing(o.owner);
        if let Some(l) = &lease {
            let p = s.peers.get_mut(&o.peer).context("peer gone")?;
            p.leased = l.units.iter().map(|u| u.frame).collect();
            p.state = if probing { "calibrating" } else { "rendering" };
        }
        Ok(lease)
    }

    fn release(&self, o: &Offer, reason: Reason) {
        let mut s = self.lock();
        let code = match reason {
            Reason::LocalPriority => "local_priority",
            Reason::NoSandbox => "no_sandbox",
            Reason::CacheFull => "cache_full",
            Reason::RelayBudget => "relay_budget",
            Reason::Failed => "worker_render_failed",
            Reason::Timeout => "worker_timeout",
            Reason::Invalid => "invalid_result",
            Reason::Cancelled => "cancelled",
            Reason::Revoked => "revoked",
            Reason::AbiMismatch => "abi_mismatch",
            Reason::Warming => "warming",
            Reason::AssetOutsideRoot => "asset_outside_root",
            Reason::LocalOnly => "local_only",
        };
        if let Some(r) = s.runs.get_mut(&o.scope.run) {
            let detail = serde_json::json!({"reason":code,"worker":o.peer.to_string()});
            let declined = !matches!(reason, Reason::LocalPriority);
            // A batch fails on the decline itself: name it, not an earlier yield.
            // A quota detail recorded just before stays.
            if r.remote_only()
                && declined
                && r.refusal
                    .as_ref()
                    .is_none_or(|v| v["reason"] == "local_priority")
            {
                r.refusal = Some(detail);
            } else {
                r.refusal.get_or_insert(detail);
            }
            r.release(o.owner);
            if declined {
                r.declined.insert(o.owner.peer);
            }
        }
        if let Some(p) = s.peers.get_mut(&o.peer) {
            p.leased.clear();
            p.state = "yielded";
            p.reason = Some(code);
        }
        self.0.changed.notify_waiters();
    }

    /// Recheck authorization at each handoff, including a fetch queued
    /// before a revoke or epoch change.
    fn input<'a>(&self, o: &'a Offer, kind: Kind, index: u32) -> Result<&'a [u8]> {
        self.authorize(&self.lock(), o)?;
        match kind {
            Kind::Manifest if index == 0 => Ok(&o.bundle.descriptor),
            Kind::Input => o
                .bundle
                .manifest
                .validated_chunk(index, o.bundle.scene.as_ref().as_ref()),
            _ => bail!("invalid offer input"),
        }
    }

    fn prepared(&self, o: &Offer, input: u64, misses: u64) -> Result<()> {
        let mut s = self.lock();
        self.authorize(&s, o)?;
        let hits = o
            .bundle
            .manifest
            .len
            .checked_sub(misses)
            .context("invalid inventory")?;
        let r = s.runs.get_mut(&o.scope.run).context("run closed")?;
        r.input += input;
        r.hits += hits;
        let p = s.peers.get_mut(&o.peer).context("peer gone")?;
        p.input += input;
        p.hits += hits;
        p.last_scene = Some(o.bundle.manifest.sha256);
        Ok(())
    }

    async fn prepare(&self, link: &mut Link, o: &Offer, traffic: &mut Traffic) -> Result<bool> {
        let mut descriptor = false;
        let mut sent = BTreeSet::new();
        let mut misses = 0;
        loop {
            let (seq, msg) = link.recv().await?;
            match msg {
                Message::Need {
                    offer,
                    kind,
                    indices,
                } if offer == o.scope.offer => {
                    ensure!(indices.len() == 1, "one transfer credit");
                    let index = indices[0];
                    match kind {
                        Kind::Manifest if !descriptor && index == 0 => descriptor = true,
                        Kind::Input if descriptor && sent.insert(index) => (),
                        _ => bail!("unrequested input"),
                    }
                    let data = self.input(o, kind, index)?;
                    if kind == Kind::Input {
                        misses += data.len() as u64;
                    }
                    traffic
                        .send(link, o.scope.at(kind, index, seq), data)
                        .await?;
                }
                Message::Prepared {
                    offer,
                    manifest_sha256,
                    observed_profile,
                } if descriptor
                    && offer == o.scope.offer
                    && manifest_sha256 == o.bundle.digest
                    && observed_profile == o.profile =>
                {
                    self.prepared(o, traffic.input, misses)?;
                    return Ok(true);
                }
                Message::Capacity {
                    offer,
                    quota,
                    required,
                    available,
                } if offer == o.scope.offer => {
                    let mut refusal = crate::worker::capacity_detail(quota, required, available);
                    refusal["worker"] = o.peer.to_string().into();
                    if let Some(r) = self.lock().runs.get_mut(&o.scope.run) {
                        r.refusal = Some(refusal);
                    }
                    self.release(o, Reason::CacheFull);
                    return Ok(false);
                }
                Message::Decline { offer, reason } if offer == o.scope.offer => {
                    self.release(o, reason);
                    return Ok(false);
                }
                _ => bail!("expected preparation"),
            }
        }
    }

    fn renew(&self, o: &Offer, attempt: Id) -> Result<()> {
        let mut s = self.lock();
        self.authorize(&s, o)?;
        let r = s.runs.get_mut(&o.scope.run).context("closed")?;
        ensure!(
            r.authority_mut(o.owner).renew(o.owner, attempt, self.now()),
            "stale lease"
        );
        Ok(())
    }

    /// [`Self::receive_unit`], recording for a batch that the worker's result (rather than
    /// its connection) failed verification, so the batch fails as `invalid_result`.
    async fn receive_frame(
        &self,
        link: &mut Link,
        o: &Offer,
        attempt: Id,
        unit: Unit,
        traffic: &mut Traffic,
    ) -> Result<bool> {
        let received = self.receive_unit(link, o, attempt, unit, traffic).await;
        if let Err(error) = &received
            && Invalid::caused(error)
            && let Some(r) = self.lock().runs.get_mut(&o.scope.run).filter(|r| {
                r.remote_only()
                    && r.refusal
                        .as_ref()
                        .is_none_or(|v| v["reason"] == "local_priority")
            })
        {
            r.refusal =
                Some(serde_json::json!({"reason":"invalid_result","worker":o.peer.to_string()}));
        }
        received
    }

    async fn receive_unit(
        &self,
        link: &mut Link,
        o: &Offer,
        attempt: Id,
        unit: Unit,
        traffic: &mut Traffic,
    ) -> Result<bool> {
        let until = tokio::time::Instant::now() + Duration::from_secs(600);
        let mut beat = tokio::time::interval(BEAT);
        let message = loop {
            tokio::select! {
                _=tokio::time::sleep_until(until)=>bail!("render timeout"),
                _=beat.tick()=>{
                    self.renew(o, attempt)?;
                    link.send(Message::Renew{attempt,ttl_ms:LEASE_MS}).await?;
                }
                msg=link.recv()=>match msg?.1 {
                    Message::Yield{attempt:a,reason}|Message::Failed{attempt:a,reason} if a==attempt=>{
                        self.release(o,reason);
                        return Ok(false);
                    }
                    Message::Progress{attempt:a,ordinal,..} if a==attempt && ordinal==unit.ordinal=>continue,
                    other=>break other,
                },
            }
        };
        let Message::Result {
            run,
            attempt: a,
            ordinal,
            profile,
            w,
            h,
            format: 1,
            len,
            sha256,
            chunk_table_root,
            timing_ms,
            warning_codes,
        } = message
        else {
            return Err(Invalid("expected result").into());
        };
        let recipe = o.bundle.manifest.recipe;
        if !(run == o.scope.run
            && a == attempt
            && ordinal == unit.ordinal
            && profile == o.profile
            && recipe.dimensions() == Some([w, h])
            && (1..=MAX_IMAGE as u64).contains(&len)
            && timing_ms <= 600_000
            && warning_codes.is_empty())
        {
            return Err(Invalid("invalid frame receipt").into());
        }
        {
            let s = self.lock();
            self.authorize(&s, o)?;
            ensure!(
                s.runs[&run]
                    .authority(o.owner)
                    .current(o.owner, attempt, ordinal, self.now()),
                "stale result"
            );
        }
        let scope = o.scope.result(attempt, ordinal);
        let before = traffic.output;
        // One wall-clock budget for the descriptor and all output chunks,
        // independent of each stream's own timeout. Renew during reads too:
        // a single valid stream may outlast the entire lease.
        let transfer = async {
            let seq = link
                .send(Message::Receive {
                    attempt,
                    ordinal,
                    kind: Kind::Table,
                    indices: vec![0],
                })
                .await?;
            let table = traffic
                .receive(
                    link,
                    scope.at(Kind::Table, 0, seq),
                    Expected::Descriptor(chunk_table_root, None),
                )
                .await?;
            let manifest = Manifest::decode(&table).map_err(|_| Invalid("undecodable table"))?;
            if !(manifest.sha256 == sha256 && manifest.len == len && manifest.recipe == recipe) {
                return Err(Invalid("wrong result table").into());
            }
            let mut image = Vec::with_capacity(len as usize);
            for (i, chunk) in manifest.chunks.iter().enumerate() {
                self.renew(o, attempt)?;
                let index = i as u32;
                let seq = link
                    .send(Message::Receive {
                        attempt,
                        ordinal,
                        kind: Kind::Output,
                        indices: vec![index],
                    })
                    .await?;
                let data = traffic
                    .receive(
                        link,
                        scope.at(Kind::Output, index, seq),
                        Expected::Chunk(*chunk),
                    )
                    .await?;
                image.extend_from_slice(&data);
            }
            tokio::task::spawn_blocking(move || {
                manifest
                    .verify(&image)
                    .map_err(|_| Invalid("result does not match its table"))?;
                Ok::<_, anyhow::Error>(image)
            })
            .await?
        };
        let image = transfer_with_renewal(
            transfer,
            || self.renew(o, attempt),
            Duration::from_secs(600),
        )
        .await?;
        let digest = self
            .commit(run, o.owner, attempt, unit, image, timing_ms)
            .await?;
        if let Some(r) = self.lock().runs.get_mut(&run) {
            r.output += traffic.output - before;
        }
        link.send(Message::Committed {
            attempt,
            ordinal,
            sha256: digest,
        })
        .await?;
        Ok(true)
    }
}

/// Only home extends the lease; traffic cannot reset the overall deadline.
async fn transfer_with_renewal<T>(
    work: impl Future<Output = Result<T>>,
    mut renew: impl FnMut() -> Result<()>,
    budget: Duration,
) -> Result<T> {
    let mut beat = tokio::time::interval(BEAT);
    let deadline = tokio::time::Instant::now() + budget;
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            _=tokio::time::sleep_until(deadline)=>bail!("result transfer timeout"),
            _=beat.tick()=>renew()?,
            result=&mut work=>return result,
        }
    }
}

#[tokio::test]
async fn slow_chunks_renew_without_extending_the_transfer_budget() {
    let mut beats = 0;
    let stalled = std::future::pending::<Result<()>>();
    let err = transfer_with_renewal(
        stalled,
        || {
            beats += 1;
            Ok(())
        },
        BEAT * 2 + Duration::from_millis(200),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("transfer timeout"));
    assert!(beats >= 3);
}
