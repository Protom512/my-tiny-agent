//! Append-only JSONL event log. State is always derived by folding the log.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use crate::event::Event;
use crate::fold;
use crate::state::State;
use crate::Result;

/// Append one event as a single JSON line and flush it to disk.
pub fn append(path: &Path, event: &Event) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, event)?;
    file.write_all(b"\n")?;
    file.flush()?;
    file.sync_data()?;
    Ok(())
}

/// Read every event in order. A malformed line reports its 1-based line number.
pub fn load(path: &Path) -> Result<Vec<Event>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let event = serde_json::from_str(&line).map_err(|error| {
            crate::Error::Schema(format!("event log line {}: {error}", index + 1))
        })?;
        events.push(event);
    }
    Ok(events)
}

/// Derive state by folding the log. Fails if the log contains an illegal transition.
pub fn load_state(path: &Path) -> Result<State> {
    let mut state = State::default();
    for event in load(path)? {
        fold::apply(&mut state, &event)?;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::*;
    use crate::state::{Budget, Scope, TransformClass};
    use uuid::Uuid;

    fn temp_log() -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("harness-log-{}", Uuid::new_v4()))
            .join("events.jsonl")
    }

    fn opened() -> Event {
        Event::with_generation(
            Some("g1".into()),
            EventBody::GenerationOpened(GenerationOpened {
                id: "g1".into(),
                class: TransformClass::Tune,
                spec_hash: "s".into(),
                oracle_hash: "o".into(),
                gate_hash: "g".into(),
                base_commit: "abc".into(),
                budget: Budget::default(),
                scope: Scope { universe: vec!["src".into()], current: vec![] },
            }),
        )
        .unwrap()
    }

    #[test]
    fn append_load_and_fold() {
        let path = temp_log();
        append(&path, &opened()).unwrap();
        append(
            &path,
            &Event::with_generation(
                Some("g1".into()),
                EventBody::ScopeChanged(ScopeChanged {
                    scope: Scope { universe: vec!["src".into()], current: vec!["src".into()] },
                }),
            )
            .unwrap(),
        )
        .unwrap();

        let events = load(&path).unwrap();
        assert_eq!(events.len(), 2);
        let state = load_state(&path).unwrap();
        assert_eq!(state.current_generation.as_deref(), Some("g1"));
        assert_eq!(state.generations["g1"].scope.current, vec!["src".to_string()]);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn malformed_line_reports_position() {
        let path = temp_log();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!("{}\nnot json\n", serde_json::to_string(&opened()).unwrap()),
        )
        .unwrap();
        let error = load(&path).unwrap_err().to_string();
        assert!(error.contains("line 2"), "{error}");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
