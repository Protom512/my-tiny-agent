//! Lab-side layout. The lab is the control plane; the subject never contains harness state.

use std::path::{Path, PathBuf};

use harness_core::blob::BlobStore;
use harness_core::event::Event;
use harness_core::fold;
use harness_core::state::State;
use harness_core::Result;

pub struct Lab {
    root: PathBuf,
}

impl Lab {
    /// The root becomes absolute: the work tree path reaches oracle and gate as text
    /// (`LAB_RESULT_FILE`), and they resolve it against their own working directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self { root: std::path::absolute(&root).unwrap_or(root) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn events(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }

    pub fn spec(&self) -> PathBuf {
        self.root.join("spec.json")
    }

    pub fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    pub fn blobs(&self) -> BlobStore {
        BlobStore::new(self.root.join("blobs"))
    }

    pub fn archive(&self, generation: &str) -> PathBuf {
        self.root.join("archive").join(generation)
    }

    /// A candidate's worker directory: the prompt it was given and what it printed.
    pub fn worker(&self, candidate: &str) -> PathBuf {
        self.root.join("worker").join(candidate)
    }

    /// State is always derived from the log. A missing log is an empty state.
    pub fn state(&self) -> Result<State> {
        let events = self.events();
        if !events.exists() {
            return Ok(State::default());
        }
        harness_core::log::load_state(&events)
    }

    /// Apply to the caller's state first, then append. The log never contains a rejected transition.
    pub fn append(&self, state: &mut State, event: Event) -> Result<()> {
        fold::apply(state, &event)?;
        harness_core::log::append(&self.events(), &event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_whatever_the_operator_passed() {
        let work = Lab::new("some/relative/lab").work();
        assert!(work.is_absolute(), "{}", work.display());
        assert!(
            work.ends_with(Path::new("some").join("relative").join("lab").join("work")),
            "{}",
            work.display()
        );
    }
}
