//! The state of a sensor that reports only changes, asked for while it listens.
//!
//! A contact, leak, motion, smoke or carbon monoxide sensor says what it
//! senses when that changes. Matter has no "unknown" for any of these, so until
//! the first report a controller reads the sensor's idle state, whatever the
//! sensor sees. Most of these sensors sleep, and one that sleeps listens just
//! after it has sent something. So the bridge asks on a frame from a sensor
//! whose state it does not have, whatever that frame is about.
//!
//! The question runs beside the radio loop and holds up no command, and it has
//! no time limit: the stack's word that it was not delivered, the sensor's
//! answer, or the sensor leaving or rejoining ends it. Undelivered, it is asked
//! again on the sensor's next frame. A sensor that takes it and has no such
//! attribute, or does not answer, is not asked again while it stays.
use crate::{controls::Link, observed::Observation, pipeline};
use anyhow::Result;
use matter_frontend::Kind;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    rc::Rc,
};

/// One sensor's state attribute and what it stands for on a Matter endpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Question {
    pub peer: (u64, u8),
    pub cluster: u16,
    pub kind: Kind,
}

impl Question {
    /// (attribute, data type) of the sensor's state.
    fn attribute(&self) -> Option<(u16, u8)> {
        Some(match self.cluster {
            zigbee_devices::ias::CLUSTER => (2, 0x19),
            0x0406 => (0, 0x18),
            crate::inputs::BINARY => (crate::inputs::PRESENT_VALUE, 0x10),
            _ => return None,
        })
    }

    pub fn is_state(&self) -> bool {
        self.attribute().is_some()
    }

    /// The Matter state (cluster, attribute, value) in a Read Attributes
    /// Response's record; nothing when the sensor does not have it.
    fn states(&self, record: &[u8]) -> Vec<(u32, u32, i64)> {
        let Some((attribute, ty)) = self.attribute() else { return Vec::new() };
        let [lo, hi] = attribute.to_le_bytes();
        let Some(value) = record.strip_prefix(&[lo, hi, 0, ty]) else { return Vec::new() };
        let one = |on: bool| vec![(self.kind.cluster(), 0, i64::from(on))];
        match (self.cluster, value) {
            (zigbee_devices::ias::CLUSTER, &[lo, hi]) => {
                let status = u16::from_le_bytes([lo, hi]);
                let alarm = status & 1 != 0;
                match self.kind {
                    Kind::SmokeAlarm | Kind::CoAlarm => crate::sources::alarm(0, self.kind, status)
                        .into_iter()
                        .filter_map(|((_, cluster, attr), value)| Some((cluster, attr, value?.into())))
                        .collect(),
                    Kind::Contact => one(!alarm),
                    _ => one(alarm),
                }
            }
            (0x0406, &[occupied @ 0..=1]) => one(occupied == 1),
            (crate::inputs::BINARY, bytes) => match crate::inputs::state(self.kind, ty, bytes) {
                Some(Some(value)) => vec![(self.kind.cluster(), 0, value.into())],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    async fn ask(self) -> Result<Vec<Observation>> {
        let Some((attribute, _)) = self.attribute() else { return Ok(Vec::new()) };
        let [lo, hi] = attribute.to_le_bytes();
        let mut link = pipeline::Pipelined;
        let member = link.resolve(self.peer.0, None).await?;
        let reply = link.exchange(&member, self.peer, self.cluster, &mut [0x10, 0, 0, lo, hi], 1, None).await?;
        Ok(self
            .states(&reply.value)
            .into_iter()
            .map(|(cluster, attr, value)| Observation::known(cluster, attr, value, reply.received))
            .collect())
    }
}

/// An answer: the Matter endpoint, the device that gave it, and its state.
pub type Answer = (u16, u64, Vec<Observation>);

#[derive(Default)]
pub struct FirstState {
    /// Endpoints whose sensor has the question, or has taken it for good.
    asked: RefCell<BTreeSet<u16>>,
    answers: RefCell<Vec<Answer>>,
}

impl FirstState {
    /// Ask unless the sensor already has the question.
    pub fn ask(self: &Rc<Self>, endpoint: u16, question: Question) {
        if question.attribute().is_none() || !self.asked.borrow_mut().insert(endpoint) {
            return;
        }
        let this = self.clone();
        pipeline::start_task(async move {
            match question.ask().await {
                Ok(states) if states.is_empty() => {}
                Ok(states) => this.answers.borrow_mut().push((endpoint, question.peer.0, states)),
                Err(_) => {
                    this.asked.borrow_mut().remove(&endpoint);
                }
            }
        });
    }
    /// The endpoint's device left, or another took its place: ask afresh.
    pub fn forget(&self, endpoint: u16) {
        self.asked.borrow_mut().remove(&endpoint);
    }
    pub fn answers(&self) -> Vec<Answer> {
        std::mem::take(&mut self.answers.borrow_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::testing;
    use matter_frontend::Technology;
    use std::time::Instant;

    fn question(cluster: u16, kind: Kind) -> Question {
        Question { peer: (7, 1), cluster, kind }
    }

    #[test]
    fn each_sensor_state_is_read_as_matter_has_it() {
        let states = |cluster, kind, record: &[u8]| question(cluster, kind).states(record);
        assert_eq!(states(0x500, Kind::Contact, &[2, 0, 0, 0x19, 0x20, 0]), [(0x45, 0, 1)], "closed");
        assert_eq!(states(0x500, Kind::Contact, &[2, 0, 0, 0x19, 1, 0]), [(0x45, 0, 0)], "open");
        assert_eq!(states(0x500, Kind::WaterLeak, &[2, 0, 0, 0x19, 1, 0]), [(0x45, 0, 1)]);
        let motion = Kind::Occupancy(Technology::Pir);
        assert_eq!(states(0x500, motion, &[2, 0, 0, 0x19, 1, 0]), [(0x406, 0, 1)]);
        assert_eq!(states(0x406, motion, &[0, 0, 0, 0x18, 1]), [(0x406, 0, 1)]);
        assert_eq!(states(0x0f, Kind::Contact, &[0x55, 0, 0, 0x10, 0]), [(0x45, 0, 1)]);
        assert!(states(0x500, Kind::SmokeAlarm, &[2, 0, 0, 0x19, 1, 0]).contains(&(0x5c, 1, 2)));
        // Unsupported, or not the type it should be.
        assert!(states(0x500, Kind::Contact, &[2, 0, 0x86]).is_empty());
        assert!(states(0x500, Kind::Contact, &[2, 0, 0, 0x21, 1, 0]).is_empty());
    }

    #[test]
    fn a_sensor_is_asked_once_and_again_only_if_the_question_was_lost() {
        testing::reset();
        let first = Rc::new(FirstState::default());
        let contact = question(0x500, Kind::Contact);
        first.ask(3, contact);
        first.ask(3, contact);
        let mut sent = testing::run();
        assert_eq!(sent.len(), 1);
        let frame = sent.pop().unwrap();
        assert_eq!((frame.peer, frame.cluster, &frame.frame[2..]), ((7, 1), 0x500, &[0, 2, 0][..]));

        // Not delivered: the next frame asks again.
        drop(frame);
        testing::poll();
        first.ask(3, contact);
        let frame = testing::run().pop().expect("asked again");
        let at = Instant::now();
        frame.answer(&[2, 0, 0, 0x19, 0, 0], at);
        testing::poll();
        let answers = first.answers();
        assert_eq!((answers.len(), answers[0].0, answers[0].1), (1, 3, 7));
        assert_eq!((answers[0].2[0].value, answers[0].2[0].received), (Some(1), at));

        // A sensor without the attribute is left alone until it joins anew.
        first.forget(3);
        first.ask(3, contact);
        testing::run().pop().unwrap().answer(&[2, 0, 0x86], at);
        testing::poll();
        first.ask(3, contact);
        assert!(testing::run().is_empty() && first.answers().is_empty());
        first.forget(3);
        first.ask(3, contact);
        assert_eq!(testing::run().len(), 1);
        testing::reset();
    }
}
