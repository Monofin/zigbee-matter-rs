//! CIE setup is a bounded interview operation; unsolicited enrollment is a session service.
use super::*;
impl Target<'_> {
    pub(super) async fn ias(
        &mut self,
        link: &mut impl InterviewIo,
        profile: u16,
        ep: u8,
        admitted: bool,
    ) -> Result<()> {
        let mut values = BTreeMap::new();
        self.read_observing(link, profile, ep, 0x500, &[0, 1, 2, 0x10, 0x11], |id, v| {
            values.insert(id, v.clone());
        })
        .await?;
        if !admitted || profile != HA {
            return Ok(());
        }
        let Some((state, kind, cie, id)) = ias_values(&values) else {
            return Ok(());
        };
        let Some((ours, zone, confirmed)) = link.prepare_ias(ep, kind, cie, state, id)? else {
            return Ok(());
        };
        if confirmed {
            (self.record)(Observation::IasEnrollment {
                endpoint: ep,
                zone_id: zone,
                confirmed: true,
            })?;
            return Ok(());
        }
        let mut body = vec![0x10, 0, 2, 0x10, 0, 0xf0];
        body.extend(ours.to_le_bytes());
        let result = self
            .exchange(
                link,
                Aps {
                    profile,
                    cluster: 0x500,
                    src: 1,
                    dst: ep,
                },
                0x500,
                body,
            )
            .await?;
        // A missing write response is an uncertain outcome. Reconcile instead of repeating it.
        if let Some(bytes) = result {
            let f = Frame::decode(&bytes)?;
            if f.header.command_id == 4 {
                ensure!(f.payload == [0], "CIE address write refused");
            } else {
                ensure!(
                    f.header.command_id == 0xb && f.payload == [2, 0],
                    "CIE address write refused"
                );
            }
        }
        let mut check = BTreeMap::new();
        self.read_observing(link, profile, ep, 0x500, &[0, 1, 0x10, 0x11], |id, v| {
            check.insert(id, v.clone());
        })
        .await?;
        let confirmed = ias_values(&check).is_some_and(|v| v == (1, kind, ours, zone));
        link.confirm_ias(ep, confirmed)?;
        (self.record)(Observation::IasEnrollment {
            endpoint: ep,
            zone_id: zone,
            confirmed,
        })?;
        Ok(())
    }
}
fn ias_values(values: &BTreeMap<u16, AttributeResult>) -> Option<(u8, u16, u64, u8)> {
    let bytes = |id, ty| match values.get(&id)? {
        AttributeResult::Value { data_type, bytes } if *data_type == ty => Some(bytes.as_slice()),
        _ => None,
    };
    let [state] = bytes(0, 0x30)? else {
        return None;
    };
    let kind = u16::from_le_bytes(bytes(1, 0x31)?.try_into().ok()?);
    let cie = u64::from_le_bytes(bytes(0x10, 0xf0)?.try_into().ok()?);
    let [id] = bytes(0x11, 0x20)? else {
        return None;
    };
    (*state <= 1).then_some((*state, kind, cie, *id))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Io {
        writes: u8,
        prepared: bool,
        confirmed: bool,
        response: Option<Callback>,
        foreign: bool,
        lose_write: bool,
    }
    impl InterviewIo for Io {
        fn select_sequence(&self, _aps: Aps, preferred: u8) -> Result<u8> {
            Ok(preferred.wrapping_add(3))
        }

        fn prepare_ias(
            &mut self,
            _ep: u8,
            kind: u16,
            cie: u64,
            state: u8,
            id: u8,
        ) -> Result<Option<(u64, u8, bool)>> {
            assert_eq!((kind, state, id), (0x15, 0, 255));
            ensure!(cie == 0, "foreign CIE");
            self.prepared = true;
            Ok(Some((7, 3, false)))
        }
        fn confirm_ias(&mut self, _ep: u8, confirmed: bool) -> Result<()> {
            self.confirmed = confirmed;
            Ok(())
        }
        async fn send(&mut self, args: &[u8]) -> Result<Vec<u8>> {
            let frame = Frame::decode(&args[16..])?;
            let mut body = vec![0x18, frame.header.sequence, 1];
            if frame.header.command_id == 2 {
                assert!(self.prepared);
                self.writes += 1;
                assert_eq!(&args[19..22], &[0x10, 0, 0xf0]);
                assert_eq!(&args[22..], &7u64.to_le_bytes());
                if self.lose_write {
                    return Ok(vec![0, 1]);
                }
                body = vec![0x18, frame.header.sequence, 4, 0];
            } else {
                let Payload::ReadAttributes(ids) = Payload::decode(frame)? else {
                    bail!("expected read")
                };
                for id in ids {
                    body.extend(id.to_le_bytes());
                    body.push(0);
                    match id {
                        0 => body.extend([0x30, u8::from(self.writes > 0)]),
                        1 => body.extend([0x31, 0x15, 0]),
                        2 => body.extend([0x19, 0, 0]),
                        0x10 => {
                            body.push(0xf0);
                            body.extend(
                                (if self.foreign {
                                    9u64
                                } else if self.writes > 0 {
                                    7
                                } else {
                                    0
                                })
                                .to_le_bytes(),
                            );
                        }
                        0x11 => body.extend([0x20, if self.writes > 0 { 3 } else { 255 }]),
                        _ => bail!("unexpected read"),
                    }
                }
            }
            let mut payload = vec![
                0,
                4,
                1,
                0,
                5,
                1,
                1,
                0,
                0,
                0,
                0,
                0,
                190,
                0,
                0x34,
                0x12,
                0,
                0,
                body.len() as u8,
            ];
            payload.extend(body);
            self.response = Some(Callback {
                received: std::time::Instant::now(),
                id: 0x45,
                payload,
            });
            Ok(vec![0, 1])
        }
        async fn receive(&mut self, _: Instant) -> Result<Option<Callback>> {
            Ok(self.response.take())
        }
    }
    #[tokio::test]
    async fn prepare_before_write_and_readback_after_missing_write_reply() -> Result<()> {
        for lose_write in [false, true] {
            let mut observations = vec![];
            let mut record = |o| {
                observations.push(o);
                Ok(())
            };
            let mut target = Target {
                record: &mut record,
                node: 0x1234,
                ieee: [1; 8],
                seq: 1,
            };
            let mut io = Io {
                writes: 0,
                prepared: false,
                confirmed: false,
                response: None,
                foreign: false,
                lose_write,
            };
            target.ias(&mut io, HA, 1, true).await?;
            assert_eq!(io.writes, 1);
            assert!(io.confirmed);
            let requested: std::collections::BTreeSet<_> = observations
                .iter()
                .filter_map(|o| match o {
                    Observation::Request { sequence, .. } => Some(*sequence),
                    _ => None,
                })
                .collect();
            assert!(observations.iter().all(|o| match o {
                Observation::Attribute { sequence, .. } => requested.contains(sequence),
                _ => true,
            }));

            assert!(observations.iter().any(|o| matches!(
                o,
                Observation::IasEnrollment {
                    endpoint: 1,
                    zone_id: 3,
                    confirmed: true
                }
            )));
        }
        Ok(())
    }
    #[tokio::test]
    async fn foreign_owner_is_not_overwritten() -> Result<()> {
        let mut target = Target {
            record: &mut |_| Ok(()),
            node: 0x1234,
            ieee: [1; 8],
            seq: 1,
        };
        let mut io = Io {
            writes: 0,
            prepared: false,
            confirmed: false,
            response: None,
            foreign: true,
            lose_write: false,
        };
        assert!(target.ias(&mut io, HA, 1, true).await.is_err());
        assert_eq!(io.writes, 0);
        Ok(())
    }
}
