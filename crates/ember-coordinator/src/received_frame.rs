//! Decoded APS metadata from an Ember incoming message.
use anyhow::{Context, Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Aps {
    pub(crate) profile: u16,
    pub(crate) cluster: u16,
    pub(crate) src: u8,
    pub(crate) dst: u8,
}
pub(crate) fn word(a: u8, b: u8) -> u16 {
    u16::from_le_bytes([a, b])
}

pub(crate) const APS_ENCRYPTION: u8 = 0x20;

pub(crate) struct Incoming<'a> {
    pub(crate) kind: u8,
    pub(crate) aps_encrypted: bool,
    pub(crate) aps: Aps,
    pub(crate) sender: u16,
    /// Quality measured at the coordinator for the last MAC hop.
    // Decoded and tested; kept for link-quality diagnostics.
    #[allow(dead_code)]
    pub(crate) last_hop_lqi: u8,
    pub(crate) body: &'a [u8],
}
pub(crate) fn incoming(bytes: &[u8]) -> Result<Incoming<'_>> {
    let [
        kind,
        p,
        q,
        c,
        d,
        src,
        dst,
        options,
        _, // APS options
        _,
        _, // APS group ID
        _, // APS sequence
        last_hop_lqi,
        _, // last-hop RSSI
        lo,
        hi,
        _,
        _,
        len,
        body @ ..,
    ] = bytes
    else {
        bail!("short incoming message")
    };
    // EZSP messageContents is length-prefixed. Firmware can append callback
    // data after that field; it does not belong to the APS payload.
    let (body, _extension) = body.split_at_checked(usize::from(*len)).with_context(|| {
        format!(
            "truncated incoming message: declared {len}, available {}",
            body.len()
        )
    })?;
    Ok(Incoming {
        kind: *kind,
        aps_encrypted: options & APS_ENCRYPTION != 0,
        aps: Aps {
            profile: word(*p, *q),
            cluster: word(*c, *d),
            src: *src,
            dst: *dst,
        },
        sender: word(*lo, *hi),
        last_hop_lqi: *last_hop_lqi,
        body,
    })
}
