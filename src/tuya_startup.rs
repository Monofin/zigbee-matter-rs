//! One read-all request per supported mains peer after coordinator startup.
//! Responses use ordinary report routing, so a query cannot invent or renew a
//! setting that the device did not actually report.
use crate::tuya::{Projection, Routes};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    services::datapoint_query,
};
use std::{collections::BTreeSet, time::Instant};
use zigbee_devices::tuya::household::CLUSTER;

fn supported(projection: &Projection) -> bool {
    // The reviewed service owns eligibility: currently MeteredSwitch,
    // DoubleSocket and Cover. Never turn this into a generic query for sleepy sensors.
    datapoint_query(projection.device, 0).is_some()
}

/// A physical peer may have many Matter functions, but receives one query.
pub fn endpoints(routes: &Routes) -> Vec<u16> {
    let mut seen = BTreeSet::new();
    routes
        .0
        .iter()
        .filter_map(|(&endpoint, projections)| {
            let projection = projections.iter().find(|p| supported(p))?;
            seen.insert(projection.peer).then_some(endpoint)
        })
        .collect()
}

pub async fn query(
    endpoint: u16,
    routes: &Routes,
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    sequence: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<()> {
    let projection = routes
        .0
        .get(&endpoint)
        .and_then(|ports| ports.iter().find(|p| supported(p)))
        .ok_or_else(|| anyhow::anyhow!("Tuya startup query is not supported for this endpoint"))?;
    ensure!(Instant::now() < until, "expired Tuya startup query");
    let member = crate::controls::resolve(radio, directory, projection.peer.0, sequence, until, other)
        .await?;
    ensure!(
        Instant::now() < until && member.current(radio),
        "expired Tuya startup membership"
    );
    let mut frame = datapoint_query(projection.device, 0)
        .ok_or_else(|| anyhow::anyhow!("Tuya startup query is not supported for this profile"))?;
    member
        .send(radio, projection.peer.1, CLUSTER, &mut frame, sequence)
        .await?;
    // Do not wait for a particular property, retry or populate a cached value.
    // Buffered and subsequent reports re-enter the normal event loop, which
    // retains ownership of unrelated reports and controller requests.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuya::Binding;
    use matter_frontend::{Kind, Technology};
    use zigbee_devices::Endpoint;

    fn projection(peer: u64, maker: &str, property: &str, kind: Kind) -> Projection {
        Projection::new(
            (peer, 1),
            &Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[0xef00],
                clients: &[],
            },
            maker,
            "TS0601",
            &Binding {
                property: property.into(),
                radar_hold_time_default: None,
            },
            kind,
        )
        .unwrap()
    }

    #[test]
    fn startup_deduplicates_physical_peers_and_queries_settings_only_mains_devices() {
        let mut routes = Routes::default();
        for (ep, p) in [
            (
                10,
                projection(1, "_TZE284_lq0ffndf", "state_left", Kind::Outlet),
            ),
            (
                11,
                projection(1, "_TZE284_lq0ffndf", "state_right", Kind::Outlet),
            ),
            (
                12,
                projection(1, "_TZE284_lq0ffndf", "child_lock", Kind::ModeSelect),
            ),
            (
                20,
                projection(2, "_TZE200_gbagoilo", "power_on_behavior", Kind::ModeSelect),
            ),
            (
                21,
                projection(3, "_TZE284_xnwxmj8z", "power_on_behavior", Kind::ModeSelect),
            ),
            (
                30,
                projection(4, "_TZE284_oitavov2", "temperature", Kind::Temperature),
            ),
            (
                31,
                projection(
                    5,
                    "_TZE204_qasjif9e",
                    "presence",
                    Kind::Occupancy(Technology::Radar),
                ),
            ),
            (
                32,
                projection(
                    6,
                    "_TZE200_rddyvrci",
                    "configuration",
                    Kind::DeviceConfiguration(491520),
                ),
            ),
        ] {
            routes.insert(ep, p).unwrap();
        }
        // The curtain motor (peer 6) is mains powered and answers a read-all.
        assert_eq!(endpoints(&routes), vec![10, 20, 21, 32]);
        assert_eq!(endpoints(&Routes::default()), Vec::<u16>::new());
    }
}
