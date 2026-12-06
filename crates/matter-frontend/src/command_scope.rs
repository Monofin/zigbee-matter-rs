//! Explicit ownership of a multi-command intent. Ordinary accepted commands keep
//! FIFO semantics; a newer admitted command retires older scene continuation.
use crate::Request;
use rs_matter::error::ErrorCode;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug)]
pub struct CommandPermit {
    pub(crate) started: std::time::Instant,
    endpoint: u16,
    generation: u64,
    current: watch::Receiver<u64>,
    first_slot: Rc<RefCell<Option<mpsc::OwnedPermit<Request>>>>,
}
impl CommandPermit {
    pub fn current(&self) -> bool {
        self.current.has_changed().is_ok() && *self.current.borrow() == self.generation
    }
    pub fn valid_for(&self, endpoint: u16) -> bool {
        self.endpoint == endpoint && self.current()
    }
    pub async fn cancelled(&self) {
        let mut current = self.current.clone();
        let _ = current
            .wait_for(|generation| *generation != self.generation)
            .await;
    }
}
struct Epochs {
    endpoints: RefCell<BTreeMap<u16, watch::Sender<u64>>>,
    changes: watch::Sender<u64>,
}
#[derive(Clone)]
pub struct Commands {
    sender: mpsc::Sender<Request>,
    epochs: Rc<Epochs>,
}
impl Commands {
    pub fn new(sender: mpsc::Sender<Request>) -> Self {
        Self {
            sender,
            epochs: Rc::new(Epochs {
                endpoints: RefCell::new(BTreeMap::new()),
                changes: watch::channel(0).0,
            }),
        }
    }
    pub fn reserve(&self, endpoint: u16) -> CommandPermit {
        let mut endpoints = self.epochs.endpoints.borrow_mut();
        let sender = endpoints
            .entry(endpoint)
            .or_insert_with(|| watch::channel(0).0);
        let generation = sender
            .borrow()
            .checked_add(1)
            .expect("command generation exhausted");
        sender.send_replace(generation);
        let next = self
            .epochs
            .changes
            .borrow()
            .checked_add(1)
            .expect("command change counter exhausted");
        self.epochs.changes.send_replace(next);
        CommandPermit {
            started: std::time::Instant::now(),
            endpoint,
            generation,
            current: sender.subscribe(),
            first_slot: Rc::default(),
        }
    }
    /// Admit the first scene operation before superseding the previous intent.
    /// All clones share this one slot; dropping an unused permit releases it.
    pub fn reserve_scene(&self, endpoint: u16) -> Result<CommandPermit, ErrorCode> {
        let slot = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|_| ErrorCode::Busy)?;
        let permit = self.reserve(endpoint);
        *permit.first_slot.borrow_mut() = Some(slot);
        Ok(permit)
    }
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.epochs.changes.subscribe()
    }
    pub(crate) fn enqueue(
        &self,
        mut request: Request,
        scope: Option<&CommandPermit>,
    ) -> Result<(), ErrorCode> {
        if scope.is_some_and(|s| !s.valid_for(request.endpoint)) {
            return Err(ErrorCode::Busy);
        }
        if let Some(scope) = scope {
            if let Some(slot) = scope.first_slot.borrow_mut().take() {
                request.permit = Some(scope.clone());
                slot.send(request);
                return Ok(());
            }
        }
        // Failed admission must not cancel an otherwise active scene.
        let slot = self.sender.try_reserve().map_err(|_| ErrorCode::Busy)?;
        if let Some(scope) = scope {
            request.permit = Some(scope.clone());
        } else if !matches!(request.operation, crate::Operation::ReadStartup { .. }) {
            self.reserve(request.endpoint);
        }
        slot.send(request);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Operation, PowerCommand};
    fn request(endpoint: u16) -> Request {
        Request {
            endpoint,
            operation: Operation::Power(PowerCommand::On),
            submitted: std::time::Instant::now(),
            deadline: std::time::Instant::now(),
            reply: tokio::sync::oneshot::channel().0,
            permit: None,
        }
    }
    #[test]
    fn a_saturated_queue_admits_each_intent_once_and_releases_waiters_on_shutdown() {
        let (sender, mut receiver) = mpsc::channel(32);
        let commands = Commands::new(sender);
        let mut waiters = Vec::new();
        for endpoint in 2..34 {
            let (reply, waiter) = tokio::sync::oneshot::channel();
            commands
                .enqueue(
                    Request {
                        reply,
                        ..request(endpoint)
                    },
                    None,
                )
                .unwrap();
            waiters.push(waiter);
        }
        assert!(matches!(
            commands.enqueue(request(99), None),
            Err(ErrorCode::Busy)
        ));
        for endpoint in 2..18 {
            assert_eq!(receiver.try_recv().unwrap().endpoint, endpoint);
        }
        for endpoint in 34..50 {
            commands.enqueue(request(endpoint), None).unwrap();
        }
        drop(receiver);
        for mut waiter in waiters {
            assert!(matches!(
                waiter.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ));
        }
        assert!(matches!(
            commands.enqueue(request(2), None),
            Err(ErrorCode::Busy)
        ));
        assert!(matches!(commands.reserve_scene(2), Err(ErrorCode::Busy)));
    }
    #[test]
    fn scene_reservation_is_atomic_and_its_first_slot_is_shared_and_released() {
        let (sender, mut receiver) = mpsc::channel(1);
        let commands = Commands::new(sender);
        let prior = commands.reserve(2);
        commands.enqueue(request(3), None).unwrap();
        assert!(matches!(commands.reserve_scene(2), Err(ErrorCode::Busy)));
        assert!(
            prior.current(),
            "rejected recall must not cancel prior completion"
        );
        receiver.try_recv().unwrap();
        let scene = commands.reserve_scene(2).unwrap();
        let cloned = scene.clone();
        assert!(!prior.current());
        assert!(
            commands.enqueue(request(3), None).is_err(),
            "scene owns first slot"
        );
        commands.enqueue(request(2), Some(&cloned)).unwrap();
        assert!(
            commands.enqueue(request(2), Some(&scene)).is_err(),
            "one reserved slot only"
        );
        assert!(receiver.try_recv().unwrap().permit.unwrap().current());
        commands.enqueue(request(2), Some(&scene)).unwrap();
        receiver.try_recv().unwrap();
        let unused = commands.reserve_scene(3).unwrap();
        drop(unused);
        commands.enqueue(request(3), None).unwrap();
    }
    #[test]
    fn configuration_reads_do_not_supersede_scene_continuation() {
        let (sender, mut receiver) = mpsc::channel(1);
        let commands = Commands::new(sender);
        let scene = commands.reserve(2);
        for level in [false, true] {
            let mut read = request(2);
            read.operation = Operation::ReadStartup { level };
            commands.enqueue(read, None).unwrap();
            assert!(scene.current());
            assert!(receiver.try_recv().unwrap().permit.is_none());
        }
    }
    #[test]
    fn scopes_are_endpoint_specific_and_shutdown_retires_them() {
        let (sender, _receiver) = mpsc::channel(1);
        let commands = Commands::new(sender);
        let old = commands.reserve(2);
        let other = commands.reserve(3);
        assert!(old.current());
        assert!(!old.valid_for(3));
        let new = commands.reserve(2);
        assert!(!old.current());
        assert!(new.current());
        assert!(other.current());
        drop(commands);
        assert!(!new.current());
        assert!(!other.current());
    }
    #[test]
    fn queue_admission_preserves_normal_commands_and_failed_admission_preserves_scene() {
        let (sender, mut receiver) = mpsc::channel(1);
        let commands = Commands::new(sender);
        let scene = commands.reserve(2);
        commands.enqueue(request(3), None).unwrap();
        assert!(commands.enqueue(request(2), None).is_err());
        assert!(scene.current());
        assert!(receiver.try_recv().unwrap().permit.is_none());
        commands.enqueue(request(2), None).unwrap();
        assert!(!scene.current());
        let accepted = receiver.try_recv().unwrap();
        commands.reserve(2);
        assert!(accepted.permit.is_none());
        assert!(commands.enqueue(request(2), Some(&scene)).is_err());
    }
}
