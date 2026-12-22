use std::path::{Path, PathBuf};
use harness_core::blob::BlobStore;
use harness_core::event::{Event, EventBody};
use harness_core::fold;
use harness_core::state::State;
use harness_core::Result;
pub struct Lab { root: PathBuf, }
impl Lab {    pub fn new(root: impl Into<PathBuf>) -> Self { let root = root.into();
        Self { root: std::path::absolute(&root).unwrap_or(root) } }
    pub fn root(&self) -> &Path { &self.root }
    pub fn events(&self) -> PathBuf { self.root.join("events.jsonl") }
    pub fn spec(&self) -> PathBuf { self.root.join("spec.json") }
    pub fn work(&self) -> PathBuf { self.root.join("work") }
    pub fn blobs(&self) -> BlobStore { BlobStore::new(self.root.join("blobs")) }
    pub fn archive(&self, generation: &str) -> PathBuf { self.root.join("archive").join(generation) }
    pub fn worker(&self, candidate: &str) -> PathBuf { self.root.join("worker").join(candidate) }
    pub fn auto_promote(&self) -> PathBuf { self.root.join("auto-promote") }
    pub fn review_gate(&self) -> PathBuf { self.root.join("review-gate") }
    pub fn state(&self) -> Result<State> { let events = self.events();
        if !events.exists() { return Ok(State::default()); }
        harness_core::log::load_state(&events) }
    pub fn append(&self, state: &mut State, event: Event) -> Result<()> { fold::apply(state, &event)?;
        harness_core::log::append(&self.events(), &event)?;
        self.refresh_active(state, &event);
        self.refresh_index();
        Ok(()) }
    fn refresh_active(&self, state: &State, event: &Event) {
        let Some(name) = self.root.file_name().and_then(|name| name.to_str()) else { return };
        let Some(path) = self.root.parent().and_then(|labs| labs.parent()).map(|harness| harness.join("dashboard").join("active.json")) else { return };
        let mut labs: Vec<String> = std::fs::read(&path).ok()
            .and_then(|bytes| serde_json::from_slice::<ActiveLabs>(&bytes).ok())
            .map(|file| file.labs).unwrap_or_default();
        match &event.body {
            EventBody::GenerationOpened(_) => { if !labs.iter().any(|lab| lab == name) { labs.push(name.to_string()); labs.sort(); } }
            EventBody::GenerationClosed(_) if !state.generations.values().any(|generation| generation.closed_at.is_none()) => {
                labs.retain(|lab| lab != name); }
            _ => return, }
        if let Ok(body) = serde_json::to_string_pretty(&ActiveLabs { labs }) {
            if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
            let _ = std::fs::write(&path, body); } }
    fn refresh_index(&self) {
        let Some(path) = self.root.parent().and_then(|labs| labs.parent()).map(|harness| harness.join("INDEX.md")) else { return };
        const START: &str = "<!-- auto:labs -->\n";
        const END: &str = "<!-- /auto:labs -->";
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let Some(begin) = text.find(START) else { return };
        let body_at = begin + START.len();
        let Some(tail_at) = text[body_at..].find(END) else { return };
        let rows = crate::overview::list(self.root.parent().unwrap()).iter().map(|lab| {
            let at = lab.last_event_at.clone().unwrap_or_default();
            let stamp = if at.is_empty() { String::new() } else { format!(" ({at})") };
            format!("- {}: {} — {}{}", lab.name, lab.status, lab.detail, stamp) }).collect::<Vec<_>>().join("\n");
        let updated = format!("{}{}\n\n{}", &text[..body_at], rows, &text[body_at + tail_at..]);
        let _ = std::fs::write(&path, updated); }
    #[cfg(test)]
    fn active_labs(&self) -> Vec<String> { let path = self.root.parent().and_then(|labs| labs.parent()).map(|harness| harness.join("dashboard").join("active.json"));
        path.and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<ActiveLabs>(&bytes).ok())
            .map(|file| file.labs).unwrap_or_default() }
}
#[derive(serde::Serialize, serde::Deserialize)]
struct ActiveLabs { labs: Vec<String> }
#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::event::{GenerationClosed, GenerationOpened};
    use harness_core::state::{Budget, CloseReason, Scope, TransformClass};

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

    #[test]
    fn appending_events_keeps_the_dashboard_active_file_in_step() {
        let root = std::env::temp_dir().join(format!("lab-active-{}", std::process::id()));
        let harness_root = root.join(".harness");
        let lab = Lab::new(harness_root.join("labs").join("lab-x"));
        std::fs::create_dir_all(lab.root()).unwrap();
        let mut state = State::default();
        let index = harness_root.join("INDEX.md");
        std::fs::write(&index, "# index\n<!-- auto:labs -->\nold line\n<!-- /auto:labs -->\n").unwrap();
        let open = Event::with_generation(Some("g1".into()), EventBody::GenerationOpened(GenerationOpened {
            id: "g1".into(), class: TransformClass::Tune, spec_hash: "s".into(), oracle_hash: "o".into(),
            gate_hash: "g".into(), base_commit: "b".into(), budget: Budget::default(), scope: Scope::default(),
        })).unwrap();
        lab.append(&mut state, open).unwrap();
        assert_eq!(lab.active_labs(), vec!["lab-x".to_string()]);
        let index_text = std::fs::read_to_string(&index).unwrap();
        assert!(index_text.contains("- lab-x: open"), "{index_text}");
        assert!(index_text.contains("<!-- /auto:labs -->"));
        assert!(index_text.starts_with("# index\n<!-- auto:labs -->\n"));
        let close = Event::with_generation(Some("g1".into()), EventBody::GenerationClosed(GenerationClosed {
            reason: CloseReason::Human })).unwrap();
        lab.append(&mut state, close).unwrap();
        assert!(lab.active_labs().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }
}
