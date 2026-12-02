use super::tests::{Endpoint, client, record};
use super::*;
use amaterasu_module_sdk::stream_lifecycle::{IssueDisposition, StreamReport};

#[test]
fn slow_queued_startup_observation_does_not_stop_the_playing_stream() {
    let mut controller = Controller::new(Settings::default()).unwrap();
    let mut endpoint = Endpoint {
        verifier_pending: true,
        deny_settlement: true,
        ..Default::default()
    };
    let runtime = client(&mut endpoint);
    let mut stream = record(State::Playing);
    stream.next_status = 0;
    controller.schedule_status(&stream, None, None, 0);
    controller.records.insert(stream.id, stream);
    controller.advance_job(&runtime, 0);
    controller.advance_job(&runtime, 5_001);
    assert!(controller.job.is_none());
    assert_eq!(controller.late_observations.len(), 1);
    for now in 5_002..6_000 {
        controller.advance_late_observations(&runtime);
        controller.schedule_background(now);
        assert_eq!(controller.late_observations.len(), 1);
        assert!(controller.job.is_none());
        assert!(controller.records[&5].state == State::Playing);
        assert!(controller.records[&5].failure.is_none());
    }
    assert!(!endpoint.commands.iter().any(|command| matches!(command,
        Command::Request { payload, .. } if payload["action"] == "stop")));
    endpoint.deny_settlement = false;
    controller.advance_late_observations(&runtime);
    assert!(controller.late_observations.is_empty());
    endpoint.verifier_pending = false;
    endpoint.verifier_reply =
        Some(json!({"ok":true,"session":23,"state":"active","cleanup_error":null}));
    controller.schedule_background(6_001);
    for now in 6_002..6_010 {
        controller.advance_job(&runtime, now);
    }
    assert!(controller.records[&5].state == State::Playing);
    assert!(controller.records[&5].observation_stale_at >= Some(36_001));
}

#[test]
fn stale_observation_warns_once_and_keeps_the_stream_playing() {
    let mut controller = Controller::new(Settings::default()).unwrap();
    let mut endpoint = Endpoint {
        verifier_pending: true,
        deny_settlement: true,
        ..Default::default()
    };
    let runtime = client(&mut endpoint);
    let mut stream = record(State::Playing);
    stream.next_status = 0;
    controller.schedule_status(&stream, None, None, 0);
    controller.records.insert(stream.id, stream);
    controller.advance_job(&runtime, 0);
    controller.advance_job(&runtime, 5_001);
    controller.schedule_background(OBSERVATION_STALE_MS - 1);
    assert!(controller.records[&5].state == State::Playing);
    controller.schedule_background(OBSERVATION_STALE_MS);
    controller.schedule_work(OBSERVATION_STALE_MS * 2);
    assert!(controller.records[&5].state == State::Playing);
    assert_eq!(controller.records[&5].failure, None);
    assert!(controller.retiring_jobs.is_empty());
    assert!(!endpoint.commands.iter().any(|command| matches!(command,
        Command::Request { payload, .. } if payload["action"] == "stop")));
    assert_eq!(controller.late_observations.len(), 1);
    let record = controller.records.get_mut(&5).unwrap();
    let reports: Vec<_> = record.issues.drain().collect();
    assert!(matches!(&reports[..], [StreamReport::Issue(issue)]
        if issue.operation == record.config.operation_id
            && issue.code == "stream_observation_lost"
            && issue.disposition == IssueDisposition::AdvisoryWarning));
}
