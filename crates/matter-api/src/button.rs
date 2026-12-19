//! A controller sees completed actions over the Matter event path.
//!
//! The cluster serves MS|MSR|MSL|MSM (0x1e) and not ActionSwitch. Apple Home
//! reads the FeatureMap when it creates the accessory and offers only a single
//! press for 0x3a (MS|MSL|MSM|AS): MSM without MSR is not conformant before
//! Matter 1.4. Each gesture is replayed as the full momentary sequence. No gesture
//! is stored in the measurement snapshot or replayed on a new subscription.

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Single,
    Double,
    Hold,
}
