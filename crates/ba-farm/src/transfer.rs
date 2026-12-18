//! An input or return stream is useful only for the outstanding request on
//! this particular connection. A hash is never a read capability.
use crate::{
    Hash, Id, endpoint,
    link::Link,
    manifest::Chunk,
    wire::{self, Bulk, Kind, Message},
};
use anyhow::{Result, ensure};
use std::time::Duration;
use tokio::time::timeout;

pub const MAX_SCENE: usize = crate::manifest::MAX_DATA as usize;

/// Keep the existing grace period, then allow one second per MiB.
/// Each individual stream still has a 30-second deadline.
pub(crate) fn staging_ms(bytes: u64) -> u32 {
    120_000 + (bytes.div_ceil(1 << 20) * 1000) as u32
}
pub const MAX_IMAGE: usize = 256 << 20;
const STREAM_BUDGET: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(crate) struct Scope {
    pub run: Id,
    pub offer: Id,
    pub attempt: Option<Id>,
    pub ordinal: Option<u32>,
}

#[derive(Clone, Copy)]
pub(crate) struct Credit {
    pub scope: Scope,
    pub kind: Kind,
    pub index: u32,
    pub request: u64,
}

impl Scope {
    pub fn at(self, kind: Kind, index: u32, request: u64) -> Credit {
        Credit {
            scope: self,
            kind,
            index,
            request,
        }
    }

    pub fn result(self, attempt: Id, ordinal: u32) -> Scope {
        Self {
            attempt: Some(attempt),
            ordinal: Some(ordinal),
            ..self
        }
    }
}

impl Credit {
    fn id(self) -> Id {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&self.request.to_be_bytes());
        id[8..12].copy_from_slice(&self.index.to_be_bytes());
        id[12] = u8::from(self.scope.attempt.is_some());
        id
    }

    fn header(self, epoch: u64, chunk: Chunk) -> Bulk {
        let Scope {
            run,
            offer,
            attempt,
            ordinal,
        } = self.scope;
        Bulk {
            epoch,
            run,
            offer,
            attempt,
            ordinal,
            transfer_id: self.id(),
            kind: self.kind,
            index: self.index,
            len: chunk.len,
            sha256: chunk.sha256,
            blake3: chunk.blake3,
        }
    }
}

/// One in-flight request per direction leaves capacity for the control
/// stream, even if the receiver stops draining a slow relay.
#[derive(Default)]
pub(crate) struct Traffic {
    pub relay_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub input: u64,
    pub output: u64,
}

impl Traffic {
    fn charge(&mut self, link: &Link, kind: Kind, len: u32) -> Result<()> {
        let len = u64::from(len);
        if endpoint::path(&link.conn).0 != "direct" {
            use std::sync::atomic::Ordering::Relaxed;
            self.relay_bytes.fetch_add(len, Relaxed);
        }
        match kind {
            Kind::Manifest | Kind::Input => self.input = self.input.saturating_add(len),
            Kind::Table | Kind::Output => self.output = self.output.saturating_add(len),
        }
        Ok(())
    }

    pub async fn send(&mut self, link: &mut Link, credit: Credit, data: &[u8]) -> Result<()> {
        let chunk = Chunk::new(data);
        self.charge(link, credit.kind, chunk.len)?;
        let header = credit.header(link.epoch, chunk);
        timeout(STREAM_BUDGET, async {
            let mut stream = link.conn.open_uni().await?;
            wire::write_bulk_header(&mut stream, &header).await?;
            stream.write_all(data).await?;
            stream.finish()?;
            ensure!(matches!(
                link.recv().await?.1,
                Message::DataAck{transfer,hash,status:0} if transfer == header.transfer_id && hash == chunk.sha256
            ),"missing transfer acknowledgement");
            Ok(())
        }).await?
    }

    pub async fn receive(
        &mut self,
        link: &Link,
        credit: Credit,
        expected: Expected,
    ) -> Result<Vec<u8>> {
        timeout(STREAM_BUDGET, async {
            let mut stream = link.conn.accept_uni().await?;
            let header = wire::read_bulk_header(&mut stream).await?;
            let chunk = match expected {
                Expected::Chunk(c) => c,
                Expected::Descriptor(sha256, len) => {
                    ensure!(
                        matches!(credit.kind, Kind::Manifest | Kind::Table)
                            && (1..=wire::MAX_BULK_NODE).contains(&header.len)
                            && len.is_none_or(|n| n == u64::from(header.len)),
                        "invalid descriptor size"
                    );
                    Chunk {
                        sha256,
                        blake3: header.blake3,
                        len: header.len,
                    }
                }
            };
            ensure!(
                header == credit.header(link.epoch, chunk),
                "unsolicited transfer"
            );
            self.charge(link, credit.kind, chunk.len)?;
            let data = stream.read_to_end(chunk.len as usize).await?;
            // Complete bytes that hash wrongly are corrupt, not a lost peer. A
            // returned chunk is the worker's verified result.
            if chunk.check(&data).is_err() {
                return Err(crate::broker::Invalid("chunk hash mismatch").into());
            }
            link.send(Message::DataAck {
                transfer: header.transfer_id,
                hash: chunk.sha256,
                status: 0,
            })
            .await?;
            Ok(data)
        })
        .await?
    }
}

pub(crate) enum Expected {
    Descriptor(Hash, Option<u64>),
    Chunk(Chunk),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_scope_is_part_of_the_receipt() {
        let input = Scope {
            run: [1; 16],
            offer: [2; 16],
            attempt: None,
            ordinal: None,
        };
        let chunk = Chunk::new(b"verified bytes");
        let a = input.at(Kind::Input, 1, 7).header(2, chunk);
        for invalid in [
            input.at(Kind::Input, 1, 7).header(3, chunk),
            input.at(Kind::Input, 1, 6).header(2, chunk),
            input.at(Kind::Input, 2, 7).header(2, chunk),
            input
                .result([3; 16], 1)
                .at(Kind::Output, 1, 7)
                .header(2, chunk),
        ] {
            assert_ne!(a, invalid);
        }
    }
}
