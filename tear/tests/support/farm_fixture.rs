//! Private farm test domains. No listener, login store or installed Baku.
use ba_farm::{
    Device, Product, Recipe,
    broker::Cohort,
    home::testing::{Driver, Participant},
    iroh::{EndpointAddr, EndpointId, SecretKey, TransportAddr},
    trust::{Role, Trust},
};
use ba_protocol::farm::RunSpec;
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};

pub const COHORT: Cohort = Cohort {
    abi: [4; 32],
    profile: [5; 32],
    device: Device::Cpu,
};
pub const GENERATION: [u8; 16] = [7; 16];

pub fn broker(root: &Path) -> Driver {
    let trust = Trust::fixture(&root.join("home"), Role::Home, [10; 32]).unwrap();
    Driver::new(trust, root.join("receipts"), COHORT).unwrap()
}

pub fn peer(lane: u8, cohort: Cohort) -> Participant {
    Participant::new(SecretKey::from_bytes(&[100 + lane; 32]).public(), cohort)
}

pub fn address(home: EndpointId) -> EndpointAddr {
    EndpointAddr::from_parts(
        home,
        [TransportAddr::Ip(SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            4433,
        )))],
    )
}

pub fn sequence(frames: Vec<i32>) -> RunSpec {
    RunSpec {
        calibration: Default::default(),
        session: "shot".into(),
        job: Some("job-1-1".into()),
        recipe: Recipe {
            product: Product::Sequence,
            device: Device::Cpu,
            width: 8,
            height: 8,
            percentage: 100,
            samples: 1,
        },
        frames,
        chunk_size: 1,
        placement: Default::default(),
    }
}
