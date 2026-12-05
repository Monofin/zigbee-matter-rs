//! ZCL R8 §4.13.2.1 uses a single-precision fraction. Some PM2.5 products
//! instead report a mass concentration. Their known wire unit is part of the
//! fingerprint rather than inferred from the magnitude of an individual sample.
//! VINDSTYRKA reports a float on endpoint 1, cluster 0x042A, attribute 0.
//! The pinned [IKEA converter] selects the [PM2.5 mass conversion]; the
//! [DDF] supplies the manufacturer/model pair and endpoint.
//!
//! [IKEA converter]: https://github.com/Koenkk/zigbee-herdsman-converters/blob/ed29f80014f11cd3234e0e7371d1aace44e08982/src/devices/ikea.ts
//! [PM2.5 mass conversion]: https://github.com/Koenkk/zigbee-herdsman-converters/blob/ed29f80014f11cd3234e0e7371d1aace44e08982/src/lib/modernExtend.ts
//! [DDF]: https://github.com/dresden-elektronik/deconz-rest-plugin/blob/c24e81cf01c121583887acea24e647c3496ebd9a/devices/ikea/vindstyrka_air_quality_sensor.json
use matter_frontend::AirSubstance;
use zigbee_devices::Endpoint;

pub fn candidates<'a>(
    ep: &'a Endpoint<'a>,
    maker: &'a str,
    model: &'a str,
) -> impl Iterator<Item = AirSubstance> + 'a {
    use AirSubstance::*;
    [
        CarbonMonoxide,
        CarbonDioxide,
        NitrogenDioxide,
        Ozone,
        Formaldehyde,
        Pm25Mass,
    ]
    .into_iter()
    .filter(move |s| supported(*s, ep, maker, model))
}

pub fn supported(substance: AirSubstance, ep: &Endpoint<'_>, maker: &str, model: &str) -> bool {
    zigbee_devices::measurement::environment::for_endpoint(ep)
        .any(|r| r.cluster == substance.cluster() as u16)
        && (substance != AirSubstance::Pm25Mass
            || (ep.id == 1 && maker == "IKEA of Sweden" && model == "VINDSTYRKA"))
}

pub fn measured_value(substance: AirSubstance, ty: u8, bytes: &[u8]) -> Option<i32> {
    if ty != 0x39 {
        return None;
    }
    let raw = f32::from_le_bytes(bytes.try_into().ok()?);
    // A Zigbee unknown (NaN) invalidates the previous sample immediately.
    let value = if raw.is_nan() {
        f32::NAN
    } else if substance == AirSubstance::Pm25Mass && raw.is_finite() && raw >= 0.0 {
        raw
    } else if substance != AirSubstance::Pm25Mass && (0.0..=1.0).contains(&raw) {
        raw * 1_000_000.0
    } else {
        return None;
    };
    Some(value.to_bits() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pm25_requires_a_mass_based_profile() {
        let ep = Endpoint {
            id: 1,
            profile: 0x0104,
            servers: &[0x042a],
            clients: &[],
        };
        assert!(supported(
            AirSubstance::Pm25Mass,
            &ep,
            "IKEA of Sweden",
            "VINDSTYRKA"
        ));
        assert!(!supported(
            AirSubstance::Pm25Mass,
            &ep,
            "other",
            "VINDSTYRKA"
        ));
        let client = Endpoint {
            servers: &[],
            clients: &[0x042a],
            ..ep
        };
        assert!(!supported(
            AirSubstance::Pm25Mass,
            &client,
            "IKEA of Sweden",
            "VINDSTYRKA"
        ));
    }
    #[test]
    fn only_physical_fractions_and_zcl_unknown_are_accepted() {
        let gas = AirSubstance::CarbonDioxide;
        for n in [-0.1f32, 1.1, f32::INFINITY] {
            assert_eq!(measured_value(gas, 0x39, &n.to_le_bytes()), None);
        }
        assert!(measured_value(gas, 0x39, &f32::NAN.to_le_bytes()).is_some());
        assert_eq!(measured_value(gas, 0x21, &[1, 0]), None);
        assert_eq!(
            measured_value(gas, 0x39, &0.125f32.to_le_bytes()),
            Some(125000f32.to_bits() as i32)
        );
    }
}
