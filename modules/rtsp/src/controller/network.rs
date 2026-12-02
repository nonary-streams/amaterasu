use super::*;
use amaterasu_module_sdk::stream_lifecycle::{LifecycleLayer, StreamIssue};

impl Controller {
    pub(super) fn poll_transport(&mut self, now: u64) {
        let events = self
            .transport
            .as_mut()
            .map(|transport| transport.poll(now))
            .unwrap_or_default();
        for event in events {
            match event {
                Event::Request {
                    connection,
                    ticket,
                    request,
                } => {
                    if self.job.is_none() && self.pending_network.is_empty() {
                        self.handle_network(connection, ticket, request, now);
                    } else if self.pending_network.len() < MAX_PENDING_NETWORK {
                        self.pending_network.push_back(PendingNetwork {
                            connection,
                            ticket,
                            request,
                        });
                    } else {
                        self.reply_status(connection, request.cseq, 503);
                    }
                }
                Event::Disconnected {
                    connection,
                    ticket,
                    reason,
                } => self.disconnected(connection, ticket, reason),
            }
        }
    }

    pub(super) fn process_pending_network(&mut self, now: u64) {
        if let Some(pending) = self.pending_network.pop_front() {
            self.handle_network(pending.connection, pending.ticket, pending.request, now);
        }
    }

    pub(super) fn handle_network(
        &mut self,
        connection: u64,
        ticket: u64,
        request: Request,
        now: u64,
    ) {
        let Some(mut record) = self.records.remove(&ticket) else {
            self.reply_status(connection, request.cseq, 454);
            return;
        };
        if !matches!(record.state, State::Ready | State::Playing) {
            self.reply_status(connection, request.cseq, 455);
            self.records.insert(ticket, record);
            return;
        }
        if record.state == State::Ready
            && self.shutdown_deadline.is_some()
            && request.method == amaterasu_gamestream::rtsp::Method::Play
        {
            // Existing prepared ownership remains available until DAG-ordered
            // quiescence. The shutdown announcement admits no new native start.
            self.reply_status(connection, request.cseq, 503);
            self.records.insert(ticket, record);
            return;
        }
        if record.state == State::Ready && now >= record.expires {
            self.reply_status(connection, request.cseq, 454);
            record.close(Some("prepare_expired"));
            self.revoke_ticket(ticket);
            self.records.insert(ticket, record);
            return;
        }
        let result = record
            .negotiation
            .as_mut()
            .ok_or(amaterasu_gamestream::rtsp::negotiation::Error::InvalidLaunch)
            .and_then(|negotiation| negotiation.handle(ticket, &request));
        match result {
            Ok(NegotiationStep::Reply(reply)) => {
                if !self.reply_bytes(connection, &reply) {
                    record.close(Some("response_unavailable"));
                    self.revoke_ticket(record.id);
                }
            }
            Ok(NegotiationStep::Action {
                ticket: action_ticket,
                action: Action::Announce(announce),
            }) => {
                let success = record.accept_announce(&announce);
                let completed = self.finish_immediate_action(
                    &mut record,
                    connection,
                    action_ticket,
                    success,
                    "configuration_mismatch",
                );
                if completed && success {
                    if record.extension_offer.is_some()
                        && request.header("x-amaterasu-codec-fallback")
                            == Some("pyrowave_bitstream_mismatch")
                    {
                        record.issues.push_logged(
                            None,
                            StreamIssue::demoted(
                                record.config.operation_id.clone(),
                                LifecycleLayer::Rtsp,
                                "announce",
                                "client_codec_fallback",
                                "standard_video",
                            )
                            .because("client_reported_pyrowave_bitstream_mismatch"),
                        );
                    }
                    for adjustment in &record.adjustments {
                        if self.pending_adjustment_logs.len() < 64 {
                            self.pending_adjustment_logs.push_back(
                                json!({
                                    "event":"stream_adjustment", "stream":record.config.history_activity_id.as_deref().unwrap_or(&record.config.operation_id),
                                    "code":adjustment.code,"requested":adjustment.requested,
                                    "effective":adjustment.effective
                                })
                                .to_string(),
                            );
                        }
                    }
                    self.pending_ignored_client_features |= announce.client_feature_flags
                        & !amaterasu_gamestream::sdp::KNOWN_CLIENT_FEATURE_FLAGS;
                }
                if !completed {
                    record.negotiated_encryption = None;
                    record.client_feature_flags = None;
                    record.capture_timing = false;
                    record.negotiated_color = None;
                    record.negotiated_video = None;
                }
            }
            Ok(NegotiationStep::Action {
                ticket: action_ticket,
                action: Action::ExtensionAnnounce(announce),
            }) => {
                let success = record.accept_extension_announce(&announce);
                let completed = self.finish_immediate_action(
                    &mut record,
                    connection,
                    action_ticket,
                    success,
                    "unsupported_video_format",
                );
                if !completed {
                    record.extension_announce = None;
                }
            }
            Ok(NegotiationStep::Action {
                ticket: action_ticket,
                action: Action::Play,
            }) => {
                let Some(session) = record.session else {
                    self.fail_network_action(
                        &mut record,
                        connection,
                        action_ticket,
                        "session_unavailable",
                    );
                    self.records.insert(ticket, record);
                    return;
                };
                let Some(payload) = record.authenticated_start_payload(session) else {
                    self.fail_network_action(
                        &mut record,
                        connection,
                        action_ticket,
                        "negotiation_failed",
                    );
                    self.records.insert(ticket, record);
                    return;
                };
                self.schedule_arm(&mut record, payload, connection, action_ticket, now);
            }
            Ok(NegotiationStep::Action {
                ticket: action_ticket,
                action: Action::Teardown,
            }) => {
                record.close(None);
                let call = self.stop_call(&record);
                self.job = Some(Job {
                    ticket,
                    phase: Phase::Stop,
                    call,
                    caller: None,
                    network: Some((connection, action_ticket)),
                    deadline: self.cleanup_deadline(now),
                });
            }
            Err(error) => {
                eprintln!(
                    "amaterasu rtsp rejection ticket={ticket} method={:?} cseq={} status={} reason={error:?}",
                    request.method,
                    request.cseq,
                    error.status()
                );
                let replied = self.reply_status(connection, request.cseq, error.status());
                record.close(Some("negotiation_failed"));
                if replied {
                    record.revoke_after = Some(connection);
                } else {
                    self.revoke_ticket(record.id);
                }
            }
        }
        self.records.insert(ticket, record);
    }

    pub(super) fn schedule_arm(
        &mut self,
        record: &mut Record,
        payload: Value,
        connection: u64,
        action_ticket: u64,
        now: u64,
    ) {
        let deadline = record.begin_arm(now);
        if let Some(target) = &record.config.lifecycle_session_target {
            let Some(input_required) = record.lifecycle_input_required else {
                self.fail_network_action(
                    record,
                    connection,
                    action_ticket,
                    "lifecycle_input_policy_unverified",
                );
                return;
            };
            let Some(video) = record.negotiated_video_mode() else {
                self.fail_network_action(record, connection, action_ticket, "negotiation_failed");
                return;
            };
            let operation = format!("{}-lifecycle-prepare", record.operation());
            record.lifecycle_prepare_outstanding = true;
            let mut request = json!({"operation":"prepare_stream", "operation_id":operation,
                "target":target, "intent":record.config.lifecycle_intent,
                "client_context":record.config.lifecycle_client_context,
                "settings_revision":record.config.lifecycle_settings_revision,
                "requested_video":video,
                "consumer_requirements":if input_required && record.config.lifecycle_capture_mode.is_managed() { vec!["capture", "input"] } else { vec!["capture"] }});
            if let Some(source) = &record.config.borrowed_capture {
                request["borrowed_capture"] = json!(source);
            }
            let operation = self.operation_id(record, "lifecycle-prepare");
            let call = Call::for_service(
                self.settings.lifecycle_service.as_deref().unwrap_or(""),
                request,
                operation,
                None,
            );
            self.job = Some(Job {
                ticket: record.id,
                phase: Phase::LifecyclePrepare,
                call,
                caller: None,
                network: Some((connection, action_ticket)),
                deadline,
            });
            return;
        }
        self.schedule_actual_arm(record, payload, connection, action_ticket, deadline);
    }

    pub(super) fn schedule_actual_arm(
        &mut self,
        record: &mut Record,
        payload: Value,
        connection: u64,
        action_ticket: u64,
        deadline: u64,
    ) {
        let mut payload = payload;
        payload["prepare_video_before_play"] = json!(true);
        let operation = self.operation_id(record, "arm");
        self.job = Some(Job {
            ticket: record.id,
            phase: Phase::Arm,
            call: Call::for_service(&self.settings.stream_service, payload, operation, None),
            caller: None,
            network: Some((connection, action_ticket)),
            deadline,
        });
    }

    pub(super) fn finish_immediate_action(
        &mut self,
        record: &mut Record,
        connection: u64,
        action_ticket: u64,
        success: bool,
        failure: &'static str,
    ) -> bool {
        let reply = record
            .negotiation
            .as_mut()
            .and_then(|negotiation| negotiation.complete(record.id, action_ticket, success).ok());
        if let Some(reply) = reply {
            if !self.reply_bytes(connection, &reply) {
                record.close(Some("response_unavailable"));
                self.revoke_ticket(record.id);
                return false;
            }
        } else {
            record.close(Some("negotiation_failed"));
            self.revoke_ticket(record.id);
            return false;
        }
        if !success {
            record.close(Some(failure));
            record.revoke_after = Some(connection);
            return false;
        }
        true
    }

    pub(super) fn fail_network_action(
        &mut self,
        record: &mut Record,
        connection: u64,
        action_ticket: u64,
        failure: &'static str,
    ) {
        eprintln!("amaterasu rtsp action failed reason={failure}");
        let reply = record
            .negotiation
            .as_mut()
            .and_then(|negotiation| negotiation.complete(record.id, action_ticket, false).ok());
        if let Some(reply) = reply {
            if self.reply_bytes(connection, &reply) {
                record.revoke_after = Some(connection);
            } else {
                self.revoke_ticket(record.id);
            }
        } else {
            self.revoke_ticket(record.id);
        }
        record.close(Some(failure));
    }

    pub(super) fn disconnected(
        &mut self,
        connection: u64,
        ticket: Option<u64>,
        reason: &'static str,
    ) {
        self.pending_network
            .retain(|pending| pending.connection != connection);
        let Some(ticket) = ticket else {
            return;
        };
        let Some(mut record) = self.records.remove(&ticket) else {
            return;
        };
        if record.revoke_after == Some(connection) {
            record.revoke_after = None;
            if reason != "response_complete" {
                record.report_network_refusal(reason);
            }
            self.revoke_ticket(ticket);
            if record.cleanup_confirmed {
                finish_record(&mut record);
            }
            self.records.insert(ticket, record);
            return;
        }
        if reason == "response_complete" {
            self.records.insert(ticket, record);
            return;
        }
        eprintln!(
            "amaterasu rtsp connection interrupted ticket={ticket} state={:?} reason={reason}",
            record.state
        );
        let pending_mutation = self
            .job
            .iter_mut()
            .chain(self.retiring_jobs.values_mut())
            .find(|job| {
                job.ticket == ticket && job.network.is_some_and(|value| value.0 == connection)
            });
        let awaiting_teardown = if let Some(job) = pending_mutation {
            job.network = None;
            if matches!(job.phase, Phase::Stop | Phase::Status) {
                true
            } else {
                job.call.cancel();
                false
            }
        } else {
            false
        };
        // Each encrypted RTSP request has its own TCP connection. Losing a
        // transaction after PLAY does not establish loss of the media session.
        match record.state {
            State::Playing | State::Closing | State::CleanupFailed => {
                record.report_network_refusal(reason);
                if awaiting_teardown {
                    self.revoke_ticket(ticket);
                }
            }
            State::Closed | State::Failed => {}
            _ => {
                record.close(Some("network_disconnected"));
                self.revoke_ticket(ticket);
            }
        }
        self.records.insert(ticket, record);
    }
}
