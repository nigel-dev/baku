//! Tear's synchronous transport boundary. No sockets, runtime timers, test
//! credentials or renderer hooks enter the daemon. The production home owns
//! admission, offers, byte accounting, leases, decoding and durable receipts.
use super::{Cohort, Home, Kind, Lease, Manifest, Message, Offer, Owner, PeerLink, Reason};
use crate::{Hash, Id, Unit, invite::Invite, trust::Trust};
use anyhow::{Context, Result, ensure};
use iroh::EndpointId;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// A participant retains its previous identity after EOF so a test can
/// deliver a delayed request on the old connection.
#[derive(Clone, Copy)]
pub struct Participant {
    pub id: EndpointId,
    pub owner: Owner,
    cohort: Cohort,
}

impl Participant {
    pub fn new(id: EndpointId, cohort: Cohort) -> Self {
        Self {
            id,
            owner: Owner::new(*id.as_bytes(), 0),
            cohort,
        }
    }
}

pub struct Envelope(Offer);

impl Envelope {
    pub fn run(&self) -> Id {
        self.0.scope.run
    }

    pub fn descriptor_len(&self) -> usize {
        self.0.bundle.descriptor.len()
    }
}

pub struct Driver {
    pub home: Home,
    epoch: u64,
}

impl Driver {
    pub fn new(trust: Trust, dir: PathBuf, cohort: Cohort) -> Result<Self> {
        let mut home = Home::new(trust, dir, vec![cohort])?;
        Arc::get_mut(&mut home.0).unwrap().clock = Some(Mutex::new(Instant::now()));
        Ok(Self { home, epoch: 0 })
    }

    pub fn advance(&self, delta: Duration) {
        *self.home.0.clock.as_ref().unwrap().lock().unwrap() += delta;
    }

    /// Pair or resume with a previously authenticated transport identity.
    /// A refused capability advertisement never creates a ready lane.
    pub fn connect(&mut self, lane: &mut Participant, ticket: Option<&str>) -> Result<bool> {
        let message = if let Some(ticket) = ticket {
            let invite = Invite::decode(ticket, lane.id)?;
            ensure!(invite.addr.id == self.home.id(), "wrong home");
            Message::Pair {
                invite_id: invite.id,
                token: invite.token,
            }
        } else {
            Message::Resume {
                client_nonce: [0; 16],
            }
        };
        self.home.authenticate(lane.id, message, Vec::new())?;
        self.epoch += 1;
        lane.owner.epoch = self.epoch;
        let admitted =
            self.home
                .register(lane.id, lane.owner, lane.cohort, PeerLink::Controlled)?;
        if admitted {
            self.credit(*lane, true)?;
        }
        Ok(admitted)
    }

    pub fn credit(&self, lane: Participant, ready: bool) -> Result<()> {
        self.home.credit(lane.id, lane.owner, ready)
    }

    pub fn disconnect(&self, lane: Participant) {
        self.home.disconnect(lane.id, lane.owner);
    }

    pub fn offer(&self, lane: Participant) -> Result<Option<Envelope>> {
        Ok(self
            .home
            .select(lane.id, lane.owner, lane.cohort)?
            .map(Envelope))
    }

    /// Pull the descriptor and every chunk through the ordinary per-fetch
    /// authorization gate. In tests there are no cache hits on this route.
    pub fn fetch(&self, envelope: &Envelope) -> Result<Vec<u8>> {
        let o = &envelope.0;
        let descriptor = self.home.input(o, Kind::Manifest, 0)?;
        let manifest = Manifest::decode(descriptor)?;
        let mut scene = Vec::new();
        for (index, chunk) in manifest.chunks.iter().enumerate() {
            let bytes = self.home.input(o, Kind::Input, index as u32)?;
            chunk.check(bytes)?;
            scene.extend_from_slice(bytes);
        }
        manifest.verify(&scene)?;
        self.home.prepared(
            o,
            (scene.len() + descriptor.len()) as u64,
            scene.len() as u64,
        )?;
        Ok(scene)
    }

    pub fn take(&self, envelope: &Envelope) -> Result<Option<Lease>> {
        self.home.take(&envelope.0)
    }

    pub fn heartbeat(&self, envelope: &Envelope, attempt: Id) -> Result<()> {
        self.home.renew(&envelope.0, attempt)
    }

    pub fn expire(&self, run: Id) -> Result<Vec<Owner>> {
        let mut state = self.home.lock();
        let run = state.runs.get_mut(&run).context("no live run")?;
        Ok(run.scheduler.expire(self.home.now()))
    }

    pub fn yield_to_local(&self, envelope: &Envelope) {
        self.home.release(&envelope.0, Reason::LocalPriority);
    }

    /// The worker reported `reason` for its lease (`Failed`, `Decline`, ...).
    pub fn decline(&self, envelope: &Envelope, reason: Reason) {
        self.home.release(&envelope.0, reason);
    }

    /// The transport has delivered a complete, authenticated frame. A bad
    /// container must still fail the real home decoder and never be journaled.
    pub async fn deliver(
        &self,
        envelope: &Envelope,
        attempt: Id,
        unit: Unit,
        png: Vec<u8>,
    ) -> Result<Hash> {
        let o = &envelope.0;
        self.home
            .commit(o.scope.run, o.owner, attempt, unit, png, 1_000)
            .await
    }

    pub fn held(&self, run: Id, owner: Owner) -> Result<Vec<u32>> {
        let state = self.home.lock();
        let run = state.runs.get(&run).context("no live run")?;
        Ok(run.authority(owner).held_by(owner))
    }
}
