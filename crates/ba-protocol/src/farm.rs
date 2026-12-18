//! Local render-lane contract. Only the normalized numbers travel off-machine;
//! session, destination, progress and cancellation belong to the caller.
use crate::CommandError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Device {
    Cpu,
    Optix,
    Cuda,
    Hip,
    Oneapi,
    Metal,
}

impl Device {
    pub fn from_backend(s: &str) -> Option<Self> {
        Some(match s {
            "CPU" => Self::Cpu,
            "OPTIX" => Self::Optix,
            "CUDA" => Self::Cuda,
            "HIP" => Self::Hip,
            "ONEAPI" => Self::Oneapi,
            "METAL" => Self::Metal,
            _ => return None,
        })
    }

    pub fn backend(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Optix => "OPTIX",
            Self::Cuda => "CUDA",
            Self::Hip => "HIP",
            Self::Oneapi => "ONEAPI",
            Self::Metal => "METAL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Product {
    Sequence,
    Tile,
    /// One disjoint Cycles sample range of a still: samples `[offset, offset + samples)` of a
    /// render whose total is `total`, returned as scene-linear passes in a
    /// [`SPLIT_PLANES`]-plane carrier PNG (see [`Recipe::dimensions`]), never display pixels.
    /// The home combines the ranges by sample weight, then denoises and colour-manages once.
    Split {
        offset: u32,
        total: u32,
    },
}

impl Product {
    /// Whether one unit is a whole image that any admitted profile may render (a sequence
    /// frame or a sample range), as opposed to a contact-sheet tile.
    pub fn portable(self) -> bool {
        !matches!(self, Self::Tile)
    }
}

/// Float planes of a [`Product::Split`] carrier, in order: Combined R, G, B, A; Denoising
/// Normal X, Y, Z; Denoising Albedo R, G, B; the per-pixel sample fraction (Cycles' Debug
/// Sample Count: samples taken / samples in the range).
pub const SPLIT_PLANES: u32 = 11;

/// Shared by recipe admission, result frames and the PNG decoder.
pub const MAX_SIDE: u32 = 65_536;
/// Cross-platform per-file ceiling and Linux scratch volume.
pub const WORKER_FILE_BYTES: u64 = 256 << 20;
pub const WORKER_SCRATCH_BYTES: u64 = 2 << 30;

/// Effective Cycles settings, not user input. Width and height are pre-scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub product: Product,
    pub device: Device,
    pub width: u32,
    pub height: u32,
    pub percentage: u32,
    pub samples: u32,
}

impl Recipe {
    /// The size of the PNG one unit returns: the picture, or for a [`Product::Split`] range its
    /// carrier, `SPLIT_PLANES` picture-sized planes stacked top to bottom, one RGBA8 pixel per
    /// little-endian f32. `None` when the recipe is outside the farm's bounds.
    pub fn dimensions(self) -> Option<[u32; 2]> {
        let [w, h] = self.picture()?;
        match self.product {
            Product::Split { offset, total } => {
                let end = offset.checked_add(self.samples)?;
                let carrier = h.checked_mul(SPLIT_PLANES)?;
                ((1..=65_536).contains(&total)
                    && end <= total
                    && carrier <= MAX_SIDE
                    && u64::from(w) * u64::from(carrier) <= 64_000_000)
                    .then_some([w, carrier])
            }
            Product::Sequence | Product::Tile => Some([w, h]),
        }
    }

    /// The rendered picture's pixel size (width and height after the percentage).
    pub fn picture(self) -> Option<[u32; 2]> {
        if !(1..=1000).contains(&self.percentage)
            || !(1..=65_536).contains(&self.samples)
            || !(1..=MAX_SIDE).contains(&self.width)
            || !(1..=MAX_SIDE).contains(&self.height)
        {
            return None;
        }
        let w = self.width.checked_mul(self.percentage)? / 100;
        let h = self.height.checked_mul(self.percentage)? / 100;
        ((1..=MAX_SIDE).contains(&w)
            && (1..=MAX_SIDE).contains(&h)
            && w.checked_mul(h)? <= 64_000_000)
            .then_some([w, h])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub ordinal: u32,
    pub frame: i32,
    pub recipe_index: u32,
}

/// Only the home broker decides whether to issue calibration leases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Calibration {
    #[default]
    Default,
    Strict,
    Off,
}

/// Where the home broker places a run's units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    /// The ordinary pull schedule: home always renders the first unit, and a
    /// different profile must match it before contributing.
    #[default]
    Shared,
    /// One explicitly requested unit: a paired worker gets the first offer.
    /// Home renders it only if no worker takes it within a bounded wait, or
    /// the worker that took it fails. No shared-frame comparison runs: the
    /// caller accepted any trusted, compatible profile for this one unit.
    Remote,
    /// An explicitly remote-only sequence (`render.sequence --farm remote`): one or more
    /// whole frames, all on one paired worker the broker chooses when the run starts.
    /// Home never renders or calibrates a unit, even to recover: a refusal, failed unit,
    /// lost connection, revoked grant, expired wait or cancellation fails the run, and the
    /// caller publishes nothing. No shared-frame comparison runs. Brokers that predate this
    /// variant refuse the run before any upload.
    Batch,
}

impl Placement {
    pub fn is_shared(&self) -> bool {
        *self == Self::Shared
    }

    /// No unit of this run may ever be leased to home.
    pub fn remote_only(&self) -> bool {
        *self == Self::Batch
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSpec {
    #[serde(default)]
    pub calibration: Calibration,
    pub session: String,
    pub job: Option<String>,
    pub recipe: Recipe,
    pub frames: Vec<i32>,
    pub chunk_size: u32,
    /// Omitted when shared, so an ordinary run serializes as before.
    #[serde(default, skip_serializing_if = "Placement::is_shared")]
    pub placement: Placement,
}

/// Who rendered a [`Placement::Remote`] unit, or every unit of a [`Placement::Batch`] run,
/// that a paired worker committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteReceipt {
    /// The Cycles backend the worker rendered with.
    pub device: Device,
    /// The worker's public endpoint id.
    pub worker: String,
    /// Whether the worker's certified profile equals this machine's. A
    /// different profile was admitted only by the home's mixed policy.
    pub exact: bool,
}

/// Synchronous callbacks on the actor thread. `verified` may arrive out of order.
pub trait RenderLane {
    fn render(&mut self, unit: Unit) -> Result<Vec<u8>, CommandError>;
    fn verified(&mut self, unit: Unit, png: &[u8], elapsed_ms: u64) -> Result<(), CommandError>;
    /// Called once, after the broker has the scene and before the actor waits for its first
    /// reply: work this lane does alongside the workers (a split still's home sample range).
    /// An error abandons the run. Nothing is published from here.
    fn started(&mut self) -> Result<(), CommandError> {
        Ok(())
    }
}

pub enum Outcome {
    /// No lease was issued. It is safe to run the ordinary local implementation.
    Local(&'static str),
    Complete,
    /// The broker already committed every unit locally. Do not repeat it.
    HomeOnly(serde_json::Value),
    /// A separately calibrated profile contributed pixels, possibly on the same backend.
    Mixed(Device),
    /// A [`Placement::Remote`] run's unit, or every unit of a [`Placement::Batch`] run, was
    /// rendered and verified by a worker.
    Remote(RemoteReceipt),
}

/// Wire envelope: 16,384 independently verified 4 MiB leaves. The worker
/// may impose a smaller local quota; this is not a memory reservation.
pub const MAX_SCENE_BYTES: u64 = 64 << 30;

pub trait FarmClient {
    /// Cheap eligibility check before exporting a scene. Never starts a broker.
    fn available(&self, session: &str) -> bool;
    fn ineligible(&self, session: &str) -> Option<&'static str> {
        (!self.available(session)).then_some("worker_offline")
    }
    fn local_only(&self, session: &str, reason: &'static str);
    fn run(
        &self,
        spec: &RunSpec,
        scene: &[u8],
        lane: &mut dyn RenderLane,
    ) -> Result<Outcome, CommandError>;
}

#[test]
fn shared_placement_keeps_the_existing_run_encoding() {
    let mut spec = RunSpec {
        calibration: Calibration::Default,
        session: "film".into(),
        job: None,
        recipe: Recipe {
            product: Product::Sequence,
            device: Device::Metal,
            width: 64,
            height: 64,
            percentage: 100,
            samples: 1,
        },
        frames: vec![1],
        chunk_size: 1,
        placement: Placement::Shared,
    };
    let shared = serde_json::to_value(&spec).unwrap();
    assert!(shared.get("placement").is_none());
    let parsed: RunSpec = serde_json::from_value(shared).unwrap();
    assert_eq!(parsed.placement, Placement::Shared);
    spec.placement = Placement::Remote;
    let remote = serde_json::to_value(&spec).unwrap();
    assert_eq!(remote["placement"], "remote");
    let parsed: RunSpec = serde_json::from_value(remote).unwrap();
    assert_eq!(parsed.placement, Placement::Remote);
    spec.placement = Placement::Batch;
    let batch = serde_json::to_value(&spec).unwrap();
    assert_eq!(batch["placement"], "batch");
    let parsed: RunSpec = serde_json::from_value(batch).unwrap();
    assert!(parsed.placement.remote_only());
    assert!(!Placement::Remote.remote_only() && !Placement::Shared.remote_only());
}

/// A broker built before [`Placement::Batch`] knows only the shared and remote variants: it
/// must refuse a batch before accepting any scene bytes, never read it as a shared run.
#[test]
fn an_older_broker_refuses_a_batch_instead_of_sharing_it() {
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    #[allow(dead_code)]
    enum OldPlacement {
        Shared,
        Remote,
    }
    let batch = serde_json::json!("batch");
    assert!(serde_json::from_value::<OldPlacement>(batch).is_err());
}

#[test]
fn a_split_range_returns_a_bounded_carrier_of_its_picture() {
    let range = Recipe {
        product: Product::Split {
            offset: 10,
            total: 32,
        },
        device: Device::Optix,
        width: 1280,
        height: 720,
        percentage: 100,
        samples: 22,
    };
    assert_eq!(range.picture(), Some([1280, 720]));
    assert_eq!(range.dimensions(), Some([1280, 720 * SPLIT_PLANES]));
    assert!(range.product.portable() && !Product::Tile.portable());
    // The range must lie inside the total.
    for (offset, samples, total) in [(10, 23, 32), (0, 1, 0), (u32::MAX, 1, 32), (0, 2, 65_537)] {
        let bad = Recipe {
            product: Product::Split { offset, total },
            samples,
            ..range
        };
        assert_eq!(bad.dimensions(), None, "{offset}+{samples} of {total}");
    }
    // A carrier must fit the PNG side and pixel bounds: 1080p fits, 4K UHD does not.
    let full_hd = Recipe {
        width: 1920,
        height: 1080,
        ..range
    };
    assert!(full_hd.dimensions().is_some());
    let uhd = Recipe {
        width: 3840,
        height: 2160,
        ..range
    };
    assert_eq!((uhd.picture().is_some(), uhd.dimensions()), (true, None));
    // The variant round-trips through the IPC encoding.
    let json = serde_json::to_value(range).unwrap();
    assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), range);
}

#[test]
fn scaled_sides_fit_the_result_protocol() {
    let base = Recipe {
        product: Product::Sequence,
        device: Device::Cpu,
        width: 32768,
        height: 64,
        percentage: 200,
        samples: 1,
    };
    assert_eq!(base.dimensions(), Some([MAX_SIDE, 128]));
    for (width, height) in [(34000, 64), (64, 34000)] {
        assert_eq!(
            Recipe {
                width,
                height,
                ..base
            }
            .dimensions(),
            None
        );
    }
}
