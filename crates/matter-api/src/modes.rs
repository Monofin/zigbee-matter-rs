//! A discrete operating setting, independent of the backend's protocol.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub description: String,
    /// Stable mode numbers are positions in this list, never alphabetic sorting.
    pub labels: Vec<String>,
}
impl Definition {
    pub fn valid(&self) -> bool {
        !self.description.is_empty()
            && self.description.len() <= 64
            && (2..=255).contains(&self.labels.len())
            && self.labels.iter().all(|s| !s.is_empty() && s.len() <= 64)
            && self
                .labels
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == self.labels.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mode_labels_are_bounded_unique_and_preserve_identity() {
        let mut d = Definition {
            description: "Startup behaviour".into(),
            labels: vec!["Off".into(), "On".into(), "Previous".into()],
        };
        assert!(d.valid());
        d.labels.push("On".into());
        assert!(!d.valid());
        d.labels = vec!["Only one".into()];
        assert!(!d.valid());
    }
}
