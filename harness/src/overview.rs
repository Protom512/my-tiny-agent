use std::path::{Path, PathBuf};
use harness_core::state::{GenerationStatus, State};
use serde::Serialize;
use time::OffsetDateTime;
use crate::lab::Lab;
use crate::worker;
pub const FAILURE_FILE: &str = "start-failed.json";
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabLine { pub name: String,     pub status: String,
    pub last_event_at: Option<String>,     pub detail: String, }
fn now_rfc3339() -> String { OffsetDateTime::now_utc()
    .format(&time::format_description::well_known::Rfc3339).unwrap_or_default() }
pub fn record_start_failure(lab: &Path, reason: &str) {
    let value = serde_json::json!({ "schemaVersion": 1, "failedAt": now_rfc3339(), "reason": reason });
    if let Ok(text) = serde_json::to_string_pretty(&value) {
        let _ = std::fs::write(lab.join(FAILURE_FILE), text); } }
pub fn clear_start_failure(lab: &Path) { let _ = std::fs::remove_file(lab.join(FAILURE_FILE)); }
pub fn list(labs_root: &Path) -> Vec<LabLine> {
    let mut names: Vec<PathBuf> = match std::fs::read_dir(labs_root) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).map(|entry| entry.path())
            .filter(|path| path.is_dir()).collect(),
        Err(_) => return Vec::new(),     };
    names.sort();
    names.iter().map(|path| line(path)).collect() }
fn line(path: &Path) -> LabLine {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if let Ok(text) = std::fs::read_to_string(path.join(FAILURE_FILE)) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let reason = value["reason"].as_str().unwrap_or("unknown reason").to_string();
            return LabLine { name, status: "dead".into(),
                last_event_at: value["failedAt"].as_str().map(str::to_string), detail: reason }; } }
    let lab = Lab::new(path);
    if lab.events().exists() {
        return match lab.state() {
            Ok(state) => line_of_state(name, &state, last_event_at(&lab.events())),
            Err(error) => LabLine { name, status: "unknown".into(), last_event_at: None,
                detail: format!("unreadable events: {error}") }, }; }
    if let Some(reason) = logged_failure(path) {
        return LabLine { name, status: "dead".into(), last_event_at: modified_at(path.join("start.log")),
            detail: reason }; }
    if !path.join("spec.json").is_file() {
        return LabLine { name, status: "new".into(), last_event_at: None, detail: "no spec yet".into() }; }
    let detail = if path.join("task.md").is_file() { "drafted, ready to start" } else { "drafted, no task.md" };
    LabLine { name, status: "drafted".into(), last_event_at: None, detail: detail.into() } }
fn line_of_state(name: String, state: &State, at: Option<String>) -> LabLine {
    let generation = state.current_generation.as_ref()
        .and_then(|id| state.generations.get(id))
        .or_else(|| state.generations.values().max_by_key(|generation| generation.opened_at.clone()));
    let Some(generation) = generation else {
        return LabLine { name, status: "unknown".into(), last_event_at: at, detail: "no generation in events".into() }; };
    match generation.status {
        GenerationStatus::Open => {
            let last = generation.last_refusal.clone().unwrap_or_else(|| "-".into());
            LabLine { name, status: "open".into(), last_event_at: at,
                detail: format!("{} refusals, last: {last}", generation.refusals) } }
        GenerationStatus::Closed => {
            let reason = generation.close_reason.clone().map(worker::word).unwrap_or_else(|| "-".into());
            LabLine { name, status: "closed".into(), last_event_at: at, detail: reason } } } }
fn last_event_at(events: &Path) -> Option<String> {
    let text = std::fs::read_to_string(events).ok()?;
    text.lines().filter(|line| !line.trim().is_empty()).last()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .and_then(|value| value["at"].as_str().map(str::to_string)) }
fn logged_failure(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path.join("start.log")).ok()?;
    let line = text.lines().filter(|line| !line.trim().is_empty()).last()?;
    line.strip_prefix("harness: ").map(str::to_string) }
fn modified_at(path: PathBuf) -> Option<String> {
    std::fs::metadata(path).ok()?.modified().ok()
        .map(|time| OffsetDateTime::from(time)
            .format(&time::format_description::well_known::Rfc3339).unwrap_or_default()) }
#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::event::{Event, EventBody};
    use harness_core::state::{Budget, Scope};
    fn temp_lab(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("overview-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir }
    fn opened(id: &str) -> harness_core::event::GenerationOpened {
        harness_core::event::GenerationOpened {
            id: id.into(), class: harness_core::state::TransformClass::Tune,
            spec_hash: String::new(), oracle_hash: String::new(), gate_hash: String::new(),
            base_commit: "h".into(), budget: Budget::default(), scope: Scope::default(), } }
    fn open_generation(lab: &Lab, state: &mut State) {
        lab.append(state, Event::with_generation(Some("g1".into()),
            EventBody::GenerationOpened(opened("g1"))).unwrap()).unwrap(); }
    #[test]
    fn a_lab_without_a_spec_is_new() {
        let dir = temp_lab("new");
        let rows = list(&dir.parent().unwrap().to_path_buf());
        assert!(rows.iter().any(|row| row.name == dir.file_name().unwrap().to_string_lossy()
            && row.status == "new"), "{rows:?}");
        std::fs::remove_dir_all(&dir).unwrap(); }
    #[test]
    fn a_start_log_that_ends_in_a_harness_error_reads_as_dead() {
        let dir = temp_lab("logged");
        std::fs::write(dir.join("spec.json"), "{}").unwrap();
        std::fs::write(dir.join("start.log"), "harness: runner: the drafting agent timed out after 3600s\n").unwrap();
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "dead");
        assert!(row.detail.contains("timed out"), "{}", row.detail);
        assert!(row.last_event_at.is_some());
        std::fs::remove_dir_all(&dir).unwrap(); }
    #[test]
    fn a_recorded_failure_reads_back_as_dead_and_clearing_revives_it() {
        let dir = temp_lab("dead");
        record_start_failure(&dir, "the drafting agent timed out after 3600s");
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "dead");
        assert!(row.detail.contains("timed out"), "{}", row.detail);
        assert!(row.last_event_at.is_some());
        clear_start_failure(&dir);
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "new");
        std::fs::remove_dir_all(&dir).unwrap(); }
    #[test]
    fn a_drafted_lab_without_events_is_drafted() {
        let dir = temp_lab("drafted");
        std::fs::write(dir.join("spec.json"), "{}").unwrap();
        std::fs::write(dir.join("task.md"), "task").unwrap();
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "drafted");
        assert_eq!(row.detail, "drafted, ready to start");
        std::fs::remove_dir_all(&dir).unwrap(); }
    #[test]
    fn an_open_generation_reports_refusals() {
        let dir = temp_lab("open");
        let lab = Lab::new(&dir);
        let mut state = State::default();
        open_generation(&lab, &mut state);
        lab.append(&mut state, Event::with_generation(Some("g1".into()), EventBody::ProposalRefused(
            harness_core::event::ProposalRefused { reason: "worker left no changes".into() }
        )).unwrap()).unwrap();
        lab.append(&mut state, Event::with_generation(Some("g1".into()), EventBody::ProposalRefused(
            harness_core::event::ProposalRefused { reason: "no changes again".into() }
        )).unwrap()).unwrap();
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "open");
        assert_eq!(row.detail, "2 refusals, last: no changes again");
        std::fs::remove_dir_all(&dir).unwrap(); }
    #[test]
    fn a_promoted_generation_is_closed_with_its_reason() {
        let dir = temp_lab("closed");
        let lab = Lab::new(&dir);
        let mut state = State::default();
        open_generation(&lab, &mut state);
        lab.append(&mut state, Event::with_generation(Some("g1".into()),
            EventBody::GenerationClosed(harness_core::event::GenerationClosed {
                reason: harness_core::state::CloseReason::Promoted })).unwrap()).unwrap();
        let rows = list(&dir.parent().unwrap().to_path_buf());
        let row = rows.iter().find(|row| row.name == dir.file_name().unwrap().to_string_lossy()).unwrap();
        assert_eq!(row.status, "closed");
        assert_eq!(row.detail, "promoted");
        std::fs::remove_dir_all(&dir).unwrap(); }
}
