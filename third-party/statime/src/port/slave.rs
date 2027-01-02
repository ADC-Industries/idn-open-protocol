use rand::Rng;

use super::{
    state::{DelayState, PortState},
    Measurement, PeerDelayState, Port, PortActionIterator, Running,
};
use crate::{
    config::{DelayMechanism, ProtocolVersion},
    datastructures::{messages::{
        DelayRespMessage, FollowUpMessage, Header, Message, PDelayRespFollowUpMessage,
        PDelayRespMessage, SyncMessage,
    }, messages_v1},
    filters::Filter,
    port::{actions::TimestampContextInner, state::SyncState, MessageV1, PortAction, PortIdentity, TimestampContext},
    ptp_instance::PtpInstanceStateMutex,
    time::{Duration, Interval, Time},
    Clock,
};

impl<A, C: Clock, F: Filter, R, S> Port<'_, Running, A, R, C, F, S> {
    pub(super) fn handle_time_measurement<'b>(&mut self) -> PortActionIterator<'b> {
        if let Some(measurement) = self.extract_measurement() {
            // If the received message allowed the (slave) state to calculate its offset
            // from the master, update the local clock
            let filter_updates = self.filter.measurement(measurement, &mut self.clock);
            if let Some(mean_delay) = filter_updates.mean_delay {
                self.mean_delay = Some(mean_delay);
            }
            // IDN change 16: a Sync waiting for its Follow_Up, or a Delay_Req waiting for its
            // Delay_Resp, has a time from before the step. Completed after it, the offset the
            // step removed would be measured once more and the clock stepped by it again. Both
            // are dropped (the late half finds nothing to complete), and so is the last Sync's
            // offset, which a delay measured after the step would be worked out from.
            if filter_updates.stepped {
                if let PortState::Slave(ref mut state) = self.port_state {
                    state.sync_state = SyncState::Empty;
                    state.delay_state = DelayState::Empty;
                    state.last_raw_sync_offset = None;
                }
            }
            PortActionIterator::from_filter(filter_updates)
        } else {
            actions![]
        }
    }

    pub(super) fn handle_delay_timestamp(
        &mut self,
        timestamp_id: u16,
        timestamp: Time,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => match state.delay_state {
                DelayState::Measuring {
                    id,
                    send_time: Some(_),
                    ..
                } if id == timestamp_id => {
                    log::error!("Double send timestamp for delay request");
                    actions![]
                }
                DelayState::Measuring {
                    id,
                    ref mut send_time,
                    ..
                } if id == timestamp_id => {
                    *send_time = Some(timestamp);
                    self.handle_time_measurement()
                }
                _ => {
                    log::warn!("Late timestamp for delay request ignored");
                    actions![]
                }
            },
            _ => actions![],
        }
    }

    pub(super) fn handle_pdelay_timestamp(
        &mut self,
        timestamp_id: u16,
        timestamp: Time,
    ) -> PortActionIterator {
        match self.peer_delay_state {
            PeerDelayState::Measuring {
                id,
                request_send_time: Some(_),
                ..
            } if id == timestamp_id => {
                log::error!("Double send timestamp for pdelay request");
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                ref mut request_send_time,
                ..
            } if id == timestamp_id => {
                *request_send_time = Some(timestamp);
                self.handle_time_measurement()
            }
            _ => {
                log::warn!("Late timestamp for pdelay request ignored");
                actions![]
            }
        }
    }

    pub(super) fn handle_sync(
        &mut self,
        header: Header,
        message: SyncMessage,
        recv_time: Time,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received sync {:?}", header.sequence_id);
                if state.remote_master != header.source_port_identity {
                    return actions![];
                }

                // substracting correction from recv time is equivalent to adding it to send
                // time
                let corrected_recv_time = recv_time - Duration::from(header.correction_field);

                if header.two_step_flag {
                    match state.sync_state {
                        SyncState::Measuring {
                            id,
                            recv_time: Some(_),
                            ..
                        } if id == header.sequence_id => {
                            log::warn!("Duplicate sync message");
                            // Ignore the sync message
                            actions![]
                        }
                        SyncState::Measuring {
                            id,
                            ref mut recv_time,
                            ..
                        } if id == header.sequence_id => {
                            *recv_time = Some(corrected_recv_time);
                            self.handle_time_measurement()
                        }
                        _ => {
                            state.sync_state = SyncState::Measuring {
                                id: header.sequence_id,
                                send_time: None,
                                recv_time: Some(corrected_recv_time),
                            };
                            actions![]
                        }
                    }
                } else {
                    match state.sync_state {
                        SyncState::Measuring { id, .. } if id == header.sequence_id => {
                            log::warn!("Duplicate sync message");
                            // Ignore the sync message
                            actions![]
                        }
                        _ => {
                            state.sync_state = SyncState::Measuring {
                                id: header.sequence_id,
                                send_time: Some(Time::from(message.origin_timestamp)),
                                recv_time: Some(corrected_recv_time),
                            };
                            self.handle_time_measurement()
                        }
                    }
                }
            }
            _ => actions![],
        }
    }

    // TODO DRY
    pub(super) fn handle_sync_v1(
        &mut self,
        header: messages_v1::Header,
        message: messages_v1::SyncMessage,
        recv_time: Time,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received sync {:?}", header.sequence_id);
                if state.remote_master != PortIdentity::from_v1_header(&header) {
                    return actions![];
                }

                let corrected_recv_time = recv_time;

                if header.ptp_assist {
                    match state.sync_state {
                        SyncState::Measuring {
                            id,
                            recv_time: Some(_),
                            ..
                        } if id == header.sequence_id => {
                            log::warn!("Duplicate sync message");
                            // Ignore the sync message
                            actions![]
                        }
                        SyncState::Measuring {
                            id,
                            ref mut recv_time,
                            ..
                        } if id == header.sequence_id => {
                            *recv_time = Some(corrected_recv_time);
                            self.handle_time_measurement()
                        }
                        _ => {
                            state.sync_state = SyncState::Measuring {
                                id: header.sequence_id,
                                send_time: None,
                                recv_time: Some(corrected_recv_time),
                            };
                            actions![]
                        }
                    }
                } else {
                    match state.sync_state {
                        SyncState::Measuring { id, .. } if id == header.sequence_id => {
                            log::warn!("Duplicate sync message");
                            // Ignore the sync message
                            actions![]
                        }
                        _ => {
                            state.sync_state = SyncState::Measuring {
                                id: header.sequence_id,
                                send_time: Some(Time::from(message.origin_timestamp)),
                                recv_time: Some(corrected_recv_time),
                            };
                            self.handle_time_measurement()
                        }
                    }
                }
            }
            _ => actions![],
        }
    }

    pub(super) fn handle_follow_up(
        &mut self,
        header: Header,
        message: FollowUpMessage,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received FollowUp {:?}", header.sequence_id);
                if state.remote_master != header.source_port_identity {
                    return actions![];
                }

                let packet_send_time = Time::from(message.precise_origin_timestamp)
                    + Duration::from(header.correction_field);

                match state.sync_state {
                    SyncState::Measuring {
                        id,
                        send_time: Some(_),
                        ..
                    } if id == header.sequence_id => {
                        log::warn!("Duplicate FollowUp message");
                        // Ignore the followup
                        actions![]
                    }
                    SyncState::Measuring {
                        id,
                        ref mut send_time,
                        ..
                    } if id == header.sequence_id => {
                        *send_time = Some(packet_send_time);
                        self.handle_time_measurement()
                    }
                    _ => {
                        state.sync_state = SyncState::Measuring {
                            id: header.sequence_id,
                            send_time: Some(packet_send_time),
                            recv_time: None,
                        };
                        self.handle_time_measurement()
                    }
                }
            }
            _ => actions![],
        }
    }

    pub(super) fn handle_follow_up_v1(
        &mut self,
        header: messages_v1::Header,
        message: messages_v1::FollowUpMessage,
    ) -> PortActionIterator {
        // IDN change 10: matched to its Sync by associatedSequenceId (IEEE 1588-2002), not
        // its own header's sequence id, which a leader may count separately.
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received FollowUp {:?}", header.sequence_id);
                if state.remote_master != PortIdentity::from_v1_header(&header) {
                    return actions![];
                }

                let packet_send_time = Time::from(message.precise_origin_timestamp);

                match state.sync_state {
                    SyncState::Measuring {
                        id,
                        send_time: Some(_),
                        ..
                    } if id == message.associated_sequence_id => {
                        log::warn!("Duplicate FollowUp message");
                        // Ignore the followup
                        actions![]
                    }
                    SyncState::Measuring {
                        id,
                        ref mut send_time,
                        ..
                    } if id == message.associated_sequence_id => {
                        *send_time = Some(packet_send_time);
                        self.handle_time_measurement()
                    }
                    _ => {
                        state.sync_state = SyncState::Measuring {
                            id: message.associated_sequence_id,
                            send_time: Some(packet_send_time),
                            recv_time: None,
                        };
                        self.handle_time_measurement()
                    }
                }
            }
            _ => actions![],
        }
    }

    pub(super) fn handle_delay_resp(
        &mut self,
        header: Header,
        message: DelayRespMessage,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received DelayResp");
                if self.port_identity != message.requesting_port_identity
                    || state.remote_master != header.source_port_identity
                {
                    return actions![];
                }

                match state.delay_state {
                    DelayState::Measuring {
                        id,
                        recv_time: Some(_),
                        ..
                    } if id == header.sequence_id => {
                        log::warn!("Duplicate DelayResp message");
                        // Ignore the Delay response
                        actions![]
                    }
                    DelayState::Measuring {
                        id,
                        ref mut recv_time,
                        ..
                    } if id == header.sequence_id => {
                        *recv_time = Some(
                            Time::from(message.receive_timestamp)
                                - Duration::from(header.correction_field),
                        );
                        self.handle_time_measurement()
                    }
                    _ => {
                        log::warn!("Unexpected DelayResp message");
                        // Ignore the Delay response
                        actions![]
                    }
                }
            }
            _ => actions![],
        }
    }

    pub(super) fn handle_delay_resp_v1(
        &mut self,
        header: messages_v1::Header,
        message: messages_v1::DelayRespMessage,
    ) -> PortActionIterator {
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Received DelayResp v1");
                if self.port_identity != PortIdentity::from_v1_fields(message.requesting_source_uuid, message.requesting_source_port_id)
                    || state.remote_master != PortIdentity::from_v1_header(&header)
                {
                    return actions![];
                }

                match state.delay_state {
                    DelayState::Measuring {
                        id,
                        recv_time: Some(_),
                        ..
                    } if id == message.requesting_source_sequence_id => {
                        log::warn!("Duplicate DelayResp v1 message");
                        // Ignore the Delay response
                        actions![]
                    }
                    DelayState::Measuring {
                        id,
                        ref mut recv_time,
                        ..
                    } if id == message.requesting_source_sequence_id => {
                        *recv_time = Some(
                            Time::from(message.receive_timestamp),
                        );
                        self.handle_time_measurement()
                    }
                    _ => {
                        log::warn!("Unexpected DelayResp v1 message");
                        // Ignore the Delay response
                        actions![]
                    }
                }
            }
            _ => actions![],
        }
    }

    pub(super) fn handle_peer_delay_response(
        &mut self,
        header: Header,
        message: PDelayRespMessage,
        recv_time: Time,
    ) -> PortActionIterator {
        if self.port_identity != message.requesting_port_identity {
            return actions![];
        }

        match self.peer_delay_state {
            PeerDelayState::PostMeasurement {
                id,
                responder_identity,
            } if id == header.sequence_id && responder_identity != header.source_port_identity => {
                log::error!(
                    "Responses from multiple devices to peer delay request, disabling port!"
                );
                self.set_forced_port_state(PortState::Faulty);
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                responder_identity: Some(identity),
                ..
            } if id == header.sequence_id && identity != header.source_port_identity => {
                log::error!(
                    "Responses from multiple devices to peer delay request, disabling port!"
                );
                self.set_forced_port_state(PortState::Faulty);
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                response_recv_time: Some(_),
                ..
            } if id == header.sequence_id => {
                log::warn!("Duplicate PDelayResp message");
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                ref mut request_recv_time,
                ref mut response_recv_time,
                ref mut response_send_time,
                ref mut responder_identity,
                ..
            } if id == header.sequence_id => {
                *response_recv_time = Some(recv_time - Duration::from(header.correction_field));
                *request_recv_time = Some(message.request_receive_timestamp.into());
                *responder_identity = Some(header.source_port_identity);

                if !header.two_step_flag {
                    *response_send_time = Some(message.request_receive_timestamp.into());
                }
                self.handle_time_measurement()
            }
            _ => {
                log::warn!("Unexpected PDelayResp message");
                actions![]
            }
        }
    }

    pub(super) fn handle_peer_delay_response_follow_up(
        &mut self,
        header: Header,
        message: PDelayRespFollowUpMessage,
    ) -> PortActionIterator {
        if self.port_identity != message.requesting_port_identity {
            return actions![];
        }

        match self.peer_delay_state {
            PeerDelayState::PostMeasurement {
                id,
                responder_identity,
            } if id == header.sequence_id && responder_identity != header.source_port_identity => {
                log::error!(
                    "Responses from multiple devices to peer delay request, disabling port!"
                );
                self.set_forced_port_state(PortState::Faulty);
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                responder_identity: Some(identity),
                ..
            } if id == header.sequence_id && identity != header.source_port_identity => {
                log::error!(
                    "Responses from multiple devices to peer delay request, disabling port!"
                );
                self.set_forced_port_state(PortState::Faulty);
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                response_send_time: Some(_),
                ..
            } if id == header.sequence_id => {
                log::warn!("Duplicate PDelayRespFollowUp message");
                actions![]
            }
            PeerDelayState::Measuring {
                id,
                ref mut response_send_time,
                ref mut responder_identity,
                ..
            } if id == header.sequence_id => {
                *response_send_time = Some(
                    Time::from(message.response_origin_timestamp)
                        + Duration::from(header.correction_field),
                );
                *responder_identity = Some(header.source_port_identity);
                self.handle_time_measurement()
            }
            _ => {
                log::warn!("Unexpected PDelayRespFollowUp message");
                actions![]
            }
        }
    }

    fn extract_measurement(&mut self) -> Option<Measurement> {
        let mut result = Measurement::default();

        if let PeerDelayState::Measuring {
            request_send_time: Some(request_send_time),
            request_recv_time: Some(request_recv_time),
            response_send_time: Some(response_send_time),
            response_recv_time: Some(response_recv_time),
            responder_identity: Some(responder_identity),
            id,
        } = self.peer_delay_state
        {
            result.event_time = response_recv_time;
            result.peer_delay = Some(
                ((response_recv_time - request_send_time)
                    - (response_send_time - request_recv_time))
                    / 2.0,
            );
            self.peer_delay_state = PeerDelayState::PostMeasurement {
                id,
                responder_identity,
            };

            log::info!("Measurement: {:?}", result);

            if matches!(self.port_state, PortState::Faulty) {
                log::info!("Recovered port");
                self.set_forced_port_state(PortState::Listening);
            }

            return Some(result);
        }

        match self.port_state {
            PortState::Slave(ref mut state) => {
                if let SyncState::Measuring {
                    send_time: Some(send_time),
                    recv_time: Some(recv_time),
                    ..
                } = state.sync_state
                {
                    let raw_sync_offset = recv_time - send_time - self.config.delay_asymmetry;
                    result.event_time = recv_time;
                    result.raw_sync_offset = Some(raw_sync_offset);

                    if let Some(mean_delay) = self.mean_delay {
                        result.offset = Some(raw_sync_offset - mean_delay);
                    }

                    state.last_raw_sync_offset = Some(raw_sync_offset);
                    state.sync_state = SyncState::Empty;
                } else if let DelayState::Measuring {
                    send_time: Some(send_time),
                    recv_time: Some(recv_time),
                    ..
                } = state.delay_state
                {
                    let raw_delay_offset = send_time - recv_time - self.config.delay_asymmetry;
                    result.event_time = send_time;
                    result.raw_delay_offset = Some(raw_delay_offset);

                    if let Some(raw_sync_offset) = state.last_raw_sync_offset {
                        result.delay = Some((raw_sync_offset - raw_delay_offset) / 2);
                    }

                    state.delay_state = DelayState::Empty;
                } else {
                    // No measurement
                    return None;
                }

                log::info!("Measurement: {:?}", result);

                Some(result)
            }
            _ => None,
        }
    }
}

impl<A, C: Clock, F: Filter, R: Rng, S: PtpInstanceStateMutex> Port<'_, Running, A, R, C, F, S> {
    pub(super) fn send_delay_request(&mut self) -> PortActionIterator {
        match self.config.delay_mechanism {
            DelayMechanism::E2E { interval } => self.send_e2e_delay_request(interval),
            DelayMechanism::P2P { interval } => self.send_p2p_delay_request(interval),
        }
    }

    fn send_p2p_delay_request(
        &mut self,
        log_min_pdelay_req_interval: Interval,
    ) -> PortActionIterator {
        if self.config.protocol_version==ProtocolVersion::PTPv1 {
            return actions![];
        }
        let pdelay_id = self.pdelay_seq_ids.generate();

        let pdelay_req = self.instance_state.with_ref(|state| {
            Message::pdelay_req(
                &state.default_ds,
                self.port_identity,
                pdelay_id,
                self.config.minor_ptp_version.into(),
            )
        });
        let message_length = match pdelay_req.serialize(&mut self.packet_buffer) {
            Ok(length) => length,
            Err(error) => {
                log::error!("Could not serialize pdelay request: {:?}", error);
                return actions![];
            }
        };

        self.peer_delay_state = PeerDelayState::Measuring {
            id: pdelay_id,
            responder_identity: None,
            request_send_time: None,
            request_recv_time: None,
            response_send_time: None,
            response_recv_time: None,
        };

        let random = self.rng.sample::<f64, _>(rand::distributions::Open01);
        let factor = random * 2.0f64;
        let duration = log_min_pdelay_req_interval
            .as_core_duration()
            .mul_f64(factor);

        actions![
            PortAction::ResetDelayRequestTimer { duration },
            PortAction::SendEvent {
                context: TimestampContext {
                    inner: TimestampContextInner::PDelayReq { id: pdelay_id },
                },
                data: &self.packet_buffer[..message_length],
                link_local: true,
            }
        ]
    }

    fn send_e2e_delay_request(
        &mut self,
        log_min_delay_req_interval: Interval,
    ) -> PortActionIterator {
        log::debug!("send_e2e_delay_request interval: {log_min_delay_req_interval:?}");
        match self.port_state {
            PortState::Slave(ref mut state) => {
                log::debug!("Starting new delay measurement");

                let delay_id = self.delay_seq_ids.generate();
                let serialize_result = match self.config.protocol_version {
                    ProtocolVersion::PTPv2 => {
                        let delay_req = self.instance_state.with_ref(|state| {
                            Message::delay_req(
                                &state.default_ds,
                                self.port_identity,
                                delay_id,
                                self.config.minor_ptp_version.into(),
                            )
                        });
                        delay_req.serialize(&mut self.packet_buffer)
                    }
                    ProtocolVersion::PTPv1 => {
                        if self.instance_state.with_ref(|state| state.parent_ds.grandmaster_v1.is_none() ) {
                            log::warn!("grandmaster unknown");
                            Ok(0)
                        } else {
                            let delay_req = self.instance_state.with_ref(|state| {
                                MessageV1::delay_req(&state, self.port_identity, delay_id)
                            });
                            delay_req.serialize(&mut self.packet_buffer)
                        }
                    }
                };

                let message_length = match serialize_result {
                    Ok(length) => length,
                    Err(error) => {
                        log::error!("Could not serialize delay request: {:?}", error);
                        0
                    }
                };

                state.delay_state = DelayState::Measuring {
                    id: delay_id,
                    send_time: None,
                    recv_time: None,
                };

                let random = self.rng.sample::<f64, _>(rand::distributions::Open01);
                let factor = random * 2.0f64;
                let duration = log_min_delay_req_interval
                    .as_core_duration()
                    .mul_f64(factor);

                if message_length > 0 {
                    actions![
                        PortAction::ResetDelayRequestTimer { duration },
                        PortAction::SendEvent {
                            context: TimestampContext {
                                inner: TimestampContextInner::DelayReq { id: delay_id },
                            },
                            data: &self.packet_buffer[..message_length],
                            link_local: false,
                        }
                    ]
                } else {
                    actions![
                        PortAction::ResetDelayRequestTimer { duration }
                    ]
                }
            }
            _ => actions![],
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use std::{borrow::ToOwned, rc::Rc};

    use super::*;
    use crate::{
        config::{AcceptAnyMaster, PortConfig, PtpMinorVersion},
        datastructures::{
            common::{ClockIdentity, PortIdentity, TimeInterval},
            messages::MessageBody,
            messages_v1::MessageBody as MessageBodyV1,
        },
        filters::{FilterUpdate, KalmanConfiguration, KalmanFilter},
        overlay_clock::{DoNotExport, OverlayClock},
        port::{
            state::SlaveState,
            tests::{setup_test_port_custom_filter, setup_test_state},
            Measurement,
        },
        PtpInstanceState, SharedClock,
    };

    struct TestFilter {
        last_measurement: Option<Measurement>,
    }

    impl Filter for TestFilter {
        type Config = ();

        fn new(_config: Self::Config) -> Self {
            Self {
                last_measurement: None,
            }
        }

        fn measurement<C: Clock>(&mut self, m: Measurement, _clock: &mut C) -> FilterUpdate {
            self.last_measurement = Some(m);
            if let Some(delay) = m.delay {
                FilterUpdate {
                    next_update: None,
                    mean_delay: Some(delay),
                    stepped: false,
                }
            } else {
                Default::default()
            }
        }

        fn demobilize<C: Clock>(self, _clock: &mut C) {
            Default::default()
        }

        fn update<C: Clock>(&mut self, _clock: &mut C) -> FilterUpdate {
            Default::default()
        }

        fn current_estimates(&self) -> crate::filters::FilterEstimate {
            unimplemented!()
        }
    }

    #[test]
    fn test_sync_without_delay_msg() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());
        port.mean_delay = Some(Duration::from_micros(100));

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: false,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(49),
                offset: Some(Duration::from_micros(-51)),
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(49)),
                raw_delay_offset: None,
            })
        );

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                sequence_id: 15,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(1050),
        );
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_follow_up(
            Header {
                sequence_id: 15,
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(1000).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(1049),
                offset: Some(Duration::from_micros(-53)),
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(47)),
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_delay_asymmetry() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        port.config.delay_asymmetry = Duration::from_micros(100);

        let state = SlaveState::new(Default::default());
        port.mean_delay = Some(Duration::from_micros(100));

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: false,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(49),
                offset: Some(Duration::from_micros(-151)),
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(-51)),
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_sync_with_delay() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: false,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(49),
                offset: None,
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(49)),
                raw_delay_offset: None,
            })
        );

        let mut action = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = action.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: false,
        }) = action.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let req = Message::deserialize(&data).unwrap();
        let req_header = req.header;

        let _req = match req.body {
            MessageBody::DelayReq(msg) => msg,
            _ => panic!("Incorrect message type"),
        };

        let timestamp_id = match context.inner {
            TimestampContextInner::DelayReq { id } => id,
            _ => panic!("Incorrect timestamp context"),
        };

        let mut action = port.handle_delay_timestamp(timestamp_id, Time::from_micros(100));
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_delay_resp(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req_header.sequence_id,
                ..Header::new(1)
            },
            DelayRespMessage {
                receive_timestamp: Time::from_micros(253).into(),
                requesting_port_identity: req_header.source_port_identity,
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.mean_delay, Some(Duration::from_micros(100)));
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(100),
                offset: None,
                delay: Some(Duration::from_micros(100)),
                peer_delay: None,
                raw_sync_offset: None,
                raw_delay_offset: Some(Duration::from_micros(-151)),
            })
        );

        port.mean_delay = None;

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(1050),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = action.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: false,
        }) = action.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let req = Message::deserialize(&data).unwrap();
        let req_header = req.header;

        let _req = match req.body {
            MessageBody::DelayReq(msg) => msg,
            _ => panic!("Incorrect message type"),
        };

        let timestamp_id = match context.inner {
            TimestampContextInner::DelayReq { id } => id,
            _ => panic!("Incorrect timestamp context"),
        };

        let mut action = port.handle_delay_timestamp(timestamp_id, Time::from_micros(1100));
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_follow_up(
            Header {
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(1000).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(1049),
                offset: None,
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(47)),
                raw_delay_offset: None,
            })
        );

        let mut action = port.handle_delay_resp(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req_header.sequence_id,
                ..Header::new(1)
            },
            DelayRespMessage {
                receive_timestamp: Time::from_micros(1255).into(),
                requesting_port_identity: req_header.source_port_identity,
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.mean_delay, Some(Duration::from_micros(100)));
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(1100),
                offset: None,
                delay: Some(Duration::from_micros(100)),
                peer_delay: None,
                raw_sync_offset: None,
                raw_delay_offset: Some(Duration::from_micros(-153)),
            })
        );
    }

    #[test]
    fn test_follow_up_before_sync() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());
        port.mean_delay = Some(Duration::from_micros(100));

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_follow_up(
            Header {
                sequence_id: 15,
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(10).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                sequence_id: 15,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(49),
                offset: Some(Duration::from_micros(-63)),
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(37)),
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_old_followup_during() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());
        port.mean_delay = Some(Duration::from_micros(100));

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                sequence_id: 15,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_follow_up(
            Header {
                sequence_id: 14,
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(10).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_follow_up(
            Header {
                sequence_id: 15,
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(10).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.filter.last_measurement.take(), None);
    }

    #[test]
    fn test_reset_after_missing_followup() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());
        port.mean_delay = Some(Duration::from_micros(100));

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                sequence_id: 14,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_sync(
            Header {
                two_step_flag: true,
                sequence_id: 15,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(1050),
        );

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_follow_up(
            Header {
                sequence_id: 15,
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            FollowUpMessage {
                precise_origin_timestamp: Time::from_micros(1000).into(),
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(1049),
                offset: Some(Duration::from_micros(-53)),
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(47)),
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_ignore_unrelated_delayresp() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut action = port.handle_sync(
            Header {
                two_step_flag: false,
                correction_field: TimeInterval(1000.into()),
                ..Header::new(1)
            },
            SyncMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_micros(50),
        );

        // DelayReq is sent independently
        assert!(action.next().is_none());
        drop(action);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(49),
                offset: None,
                delay: None,
                peer_delay: None,
                raw_sync_offset: Some(Duration::from_micros(49)),
                raw_delay_offset: None,
            })
        );

        let mut action = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = action.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: false,
        }) = action.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();

        let timestamp_id = match context.inner {
            TimestampContextInner::DelayReq { id } => id,
            _ => panic!("Incorrect timestamp context"),
        };

        drop(action);

        let mut action = port.handle_delay_timestamp(timestamp_id, Time::from_micros(100));

        assert!(action.next().is_none());
        drop(action);
        assert_eq!(port.filter.last_measurement.take(), None);

        let req = Message::deserialize(&data).unwrap();
        let req_header = req.header;

        let _req = match req.body {
            MessageBody::DelayReq(msg) => msg,
            _ => panic!("Incorrect message type"),
        };

        let mut action = port.handle_delay_resp(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req_header.sequence_id,
                ..Header::new(1)
            },
            DelayRespMessage {
                receive_timestamp: Time::from_micros(353).into(),
                requesting_port_identity: PortIdentity {
                    port_number: 83,
                    ..Default::default()
                },
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_delay_resp(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req_header.sequence_id.wrapping_sub(1),
                ..Header::new(1)
            },
            DelayRespMessage {
                receive_timestamp: Time::from_micros(353).into(),
                requesting_port_identity: req_header.source_port_identity,
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.filter.last_measurement.take(), None);

        let mut action = port.handle_delay_resp(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req_header.sequence_id,
                ..Header::new(1)
            },
            DelayRespMessage {
                receive_timestamp: Time::from_micros(253).into(),
                requesting_port_identity: req_header.source_port_identity,
            },
        );

        assert!(action.next().is_none());
        drop(action);

        assert_eq!(port.mean_delay, Some(Duration::from_micros(100)));
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(100),
                offset: None,
                delay: Some(Duration::from_micros(100)),
                peer_delay: None,
                raw_sync_offset: None,
                raw_delay_offset: Some(Duration::from_micros(-151)),
            })
        );
    }

    #[test]
    fn test_peer_delay_1step() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());
        port.config.delay_mechanism = DelayMechanism::P2P {
            interval: Interval::from_log_2(1),
        };

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut actions = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = actions.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(50));
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let req = Message::deserialize(&data).unwrap();
        assert!(matches!(req.body, MessageBody::PDelayReq(_)));

        let mut actions = port.handle_peer_delay_response(
            Header {
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(100).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(152),
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(150),
                offset: None,
                delay: None,
                peer_delay: Some(Duration::from_micros(50)),
                raw_sync_offset: None,
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_peer_delay_2step() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());
        port.config.delay_mechanism = DelayMechanism::P2P {
            interval: Interval::from_log_2(1),
        };

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut actions = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = actions.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(50));
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let req = Message::deserialize(&data).unwrap();
        assert!(matches!(req.body, MessageBody::PDelayReq(_)));

        let mut actions = port.handle_peer_delay_response(
            Header {
                two_step_flag: true,
                correction_field: TimeInterval(1000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(101).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(154),
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_peer_delay_response_follow_up(
            Header {
                correction_field: TimeInterval(1000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespFollowUpMessage {
                response_origin_timestamp: Time::from_micros(103).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(153),
                offset: None,
                delay: None,
                peer_delay: Some(Duration::from_micros(50)),
                raw_sync_offset: None,
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_peer_delay_2step_followup_before_response() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());
        port.config.delay_mechanism = DelayMechanism::P2P {
            interval: Interval::from_log_2(1),
        };

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut actions = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = actions.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(50));
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let req = Message::deserialize(&data).unwrap();
        assert!(matches!(req.body, MessageBody::PDelayReq(_)));

        let mut actions = port.handle_peer_delay_response_follow_up(
            Header {
                correction_field: TimeInterval(1000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespFollowUpMessage {
                response_origin_timestamp: Time::from_micros(103).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_peer_delay_response(
            Header {
                two_step_flag: true,
                correction_field: TimeInterval(1000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(101).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(154),
        );
        assert!(actions.next().is_none());
        drop(actions);

        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(153),
                offset: None,
                delay: None,
                peer_delay: Some(Duration::from_micros(50)),
                raw_sync_offset: None,
                raw_delay_offset: None,
            })
        );
    }

    #[test]
    fn test_peer_delay_faulty() {
        let state = setup_test_state();

        let mut port = setup_test_port_custom_filter::<TestFilter>(&state, ());
        port.config.delay_mechanism = DelayMechanism::P2P {
            interval: Interval::from_log_2(1),
        };

        let state = SlaveState::new(Default::default());

        port.set_forced_port_state(PortState::Slave(state));

        let mut actions = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = actions.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(50));
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let req = Message::deserialize(&data).unwrap();
        assert!(matches!(req.body, MessageBody::PDelayReq(_)));

        let mut actions = port.handle_peer_delay_response(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(100).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(152),
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(150),
                offset: None,
                delay: None,
                peer_delay: Some(Duration::from_micros(50)),
                raw_sync_offset: None,
                raw_delay_offset: None,
            })
        );
        assert!(!matches!(port.port_state, PortState::Faulty));

        let mut actions = port.handle_peer_delay_response(
            Header {
                source_port_identity: PortIdentity {
                    clock_identity: Default::default(),
                    port_number: 5,
                },
                correction_field: TimeInterval(2000.into()),
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(100).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(152),
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());
        assert!(matches!(port.port_state, PortState::Faulty));

        let mut actions = port.send_delay_request();

        let Some(PortAction::ResetDelayRequestTimer { .. }) = actions.next() else {
            panic!("Unexpected action");
        };

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        let data = data.to_owned();
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(50));
        assert!(actions.next().is_none());
        drop(actions);
        assert!(port.filter.last_measurement.take().is_none());

        let req = Message::deserialize(&data).unwrap();
        assert!(matches!(req.body, MessageBody::PDelayReq(_)));

        let mut actions = port.handle_peer_delay_response(
            Header {
                correction_field: TimeInterval(2000.into()),
                sequence_id: req.header.sequence_id,
                ..Header::new(1)
            },
            PDelayRespMessage {
                request_receive_timestamp: Time::from_micros(100).into(),
                requesting_port_identity: req.header.source_port_identity,
            },
            Time::from_micros(152),
        );
        assert!(actions.next().is_none());
        drop(actions);
        assert_eq!(
            port.filter.last_measurement.take(),
            Some(Measurement {
                event_time: Time::from_micros(150),
                offset: None,
                delay: None,
                peer_delay: Some(Duration::from_micros(50)),
                raw_sync_offset: None,
                raw_delay_offset: None,
            })
        );
        assert!(!matches!(port.port_state, PortState::Faulty));
    }

    /// A clock that shows the nanoseconds the test sets, and can't be steered itself.
    #[derive(Debug, Clone)]
    struct HandClock(Rc<Cell<u64>>);

    impl Clock for HandClock {
        type Error = ();

        fn now(&self) -> Time {
            Time::from_nanos(self.0.get())
        }

        fn step_clock(&mut self, _offset: Duration) -> Result<Time, Self::Error> {
            panic!("Only the overlay is stepped");
        }

        fn set_frequency(&mut self, _ppm: f64) -> Result<Time, Self::Error> {
            panic!("Only the overlay is steered");
        }

        fn set_properties(
            &mut self,
            _time_properties_ds: &crate::config::TimePropertiesDS,
        ) -> Result<(), Self::Error> {
            panic!("Only the overlay has properties");
        }
    }

    type SiteClock = SharedClock<OverlayClock<HandClock, DoNotExport>>;

    const LEADER: PortIdentity = PortIdentity {
        clock_identity: ClockIdentity([2, 0, 0, 0, 0, 1, 0, 0]),
        port_number: 1,
    };

    /// The path's delay, each way.
    const PATH_US: u64 = 100;

    /// Whether the filter took a measurement and steers by it: it then asks to be called
    /// again. Not so for a measurement it refused, nor for one that stepped the clock.
    fn steers(mut actions: PortActionIterator) -> bool {
        matches!(
            actions.next(),
            Some(PortAction::ResetFilterUpdateTimer { .. })
        )
    }

    /// A port following LEADER with the Kalman filter, its clock an hour ahead at the start.
    /// The leader's time is the hand clock itself, so the two differ by the overlay alone.
    struct AheadFollower<'a> {
        version: ProtocolVersion,
        state: &'a RefCell<PtpInstanceState>,
        leader_nanos: Rc<Cell<u64>>,
        clock: SiteClock,
        port: Port<
            'a,
            Running,
            AcceptAnyMaster,
            rand::rngs::mock::StepRng,
            SiteClock,
            KalmanFilter,
        >,
    }

    impl<'a> AheadFollower<'a> {
        fn new(state: &'a RefCell<PtpInstanceState>, version: ProtocolVersion) -> Self {
            // (A v1 port sends no Delay_Req before it knows a v1 grandmaster.)
            state.borrow_mut().parent_ds.grandmaster_v1 = Some(Default::default());

            let leader_nanos = Rc::new(Cell::new(1_000_000_000_000_000));
            let mut clock = SharedClock::new(OverlayClock::new(
                HandClock(leader_nanos.clone()),
                DoNotExport {},
            ));
            clock.step_clock(Duration::from_secs(3600)).unwrap();

            let port = Port::<_, _, _, _, KalmanFilter>::new(
                state,
                PortConfig {
                    acceptable_master_list: AcceptAnyMaster,
                    delay_mechanism: DelayMechanism::E2E {
                        interval: Interval::from_log_2(0),
                    },
                    announce_interval: Interval::from_log_2(0),
                    announce_receipt_timeout: 3,
                    sync_interval: Interval::from_log_2(-3),
                    master_only: false,
                    delay_asymmetry: Duration::ZERO,
                    protocol_version: version,
                    minor_ptp_version: PtpMinorVersion::Zero,
                },
                KalmanConfiguration::default(),
                clock.clone(),
                Default::default(),
                rand::rngs::mock::StepRng::new(2, 1),
            );
            let (mut port, _) = port.end_bmca();
            port.set_forced_port_state(PortState::Slave(SlaveState::new(LEADER)));

            AheadFollower {
                version,
                state,
                leader_nanos,
                clock,
                port,
            }
        }

        fn pass_micros(&mut self, micros: u64) {
            self.leader_nanos
                .set(self.leader_nanos.get() + micros * 1_000);
        }

        fn leader_time(&self) -> Time {
            Time::from_nanos(self.leader_nanos.get())
        }

        /// How far the follower's clock is ahead of the leader's.
        fn ahead(&self) -> Duration {
            self.clock.now() - self.leader_time()
        }

        fn is_near_leader(&self) -> bool {
            self.ahead().abs() < Duration::from_millis(1)
        }

        /// The delay request timer, and the send time of the Delay_Req: its sequence id, and
        /// when it reaches the leader.
        fn delay_req(&mut self) -> (u16, Time) {
            let context = self
                .port
                .handle_delay_request_timer()
                .find_map(|action| match action {
                    PortAction::SendEvent { context, .. } => Some(context),
                    _ => None,
                })
                .expect("No delay request sent");
            let TimestampContextInner::DelayReq { id } = context.inner else {
                panic!("Incorrect timestamp context");
            };
            let sent = self.clock.now();
            assert!(!steers(self.port.handle_send_timestamp(context, sent)));
            (
                id,
                self.leader_time() + Duration::from_micros(PATH_US as i64),
            )
        }

        fn delay_resp(&mut self, id: u16, received: Time) -> bool {
            steers(match self.version {
                ProtocolVersion::PTPv2 => self.port.handle_delay_resp(
                    Header {
                        source_port_identity: LEADER,
                        sequence_id: id,
                        ..Header::new(0)
                    },
                    DelayRespMessage {
                        receive_timestamp: received.into(),
                        requesting_port_identity: Default::default(),
                    },
                ),
                ProtocolVersion::PTPv1 => {
                    let request = messages_v1::Header {
                        sequence_id: id,
                        ..Default::default()
                    };
                    let message = MessageV1::delay_resp(0, LEADER, &request, received);
                    let MessageBodyV1::DelayResp(body) = message.body else {
                        panic!("Incorrect message type");
                    };
                    self.port.handle_delay_resp_v1(message.header, body)
                }
            })
        }

        /// A two-step Sync the leader sends now, handled as it arrives: when it was sent.
        fn sync(&mut self, id: u16) -> Time {
            let sent = self.leader_time();
            self.pass_micros(PATH_US);
            let arrived = self.clock.now();
            let steered = steers(match self.version {
                ProtocolVersion::PTPv2 => self.port.handle_sync(
                    Header {
                        two_step_flag: true,
                        source_port_identity: LEADER,
                        sequence_id: id,
                        ..Header::new(0)
                    },
                    SyncMessage {
                        origin_timestamp: sent.into(),
                    },
                    arrived,
                ),
                ProtocolVersion::PTPv1 => {
                    let message = MessageV1::sync(&self.state.borrow(), LEADER, id, 0, sent);
                    let MessageBodyV1::Sync(body) = message.body else {
                        panic!("Incorrect message type");
                    };
                    self.port.handle_sync_v1(message.header, body, arrived)
                }
            });
            assert!(!steered, "A two-step Sync is no measurement by itself");
            sent
        }

        fn follow_up(&mut self, id: u16, sent: Time) -> bool {
            steers(match self.version {
                ProtocolVersion::PTPv2 => self.port.handle_follow_up(
                    Header {
                        source_port_identity: LEADER,
                        sequence_id: id,
                        ..Header::new(0)
                    },
                    FollowUpMessage {
                        precise_origin_timestamp: sent.into(),
                    },
                ),
                ProtocolVersion::PTPv1 => {
                    let message = MessageV1::follow_up(0, LEADER, id, sent);
                    let MessageBodyV1::FollowUp(body) = message.body else {
                        panic!("Incorrect message type");
                    };
                    self.port.handle_follow_up_v1(message.header, body)
                }
            })
        }

        /// The next Delay_Req and Sync are measured as usual, and the clock stays with the
        /// leader's.
        fn assert_follows_on(&mut self) {
            self.pass_micros(100_000);
            let (id, received) = self.delay_req();
            self.pass_micros(2 * PATH_US);
            assert!(self.delay_resp(id, received), "{:?}", self.version);

            self.pass_micros(1_000);
            let sent = self.sync(8);
            assert!(self.follow_up(8, sent), "{:?}", self.version);
            assert!(self.is_near_leader(), "{:?}", self.version);
        }
    }

    /// IDN change 16: a Delay_Req sent before the step, answered after it.
    #[test]
    fn test_delay_resp_after_step_does_not_step_again() {
        for version in [ProtocolVersion::PTPv2, ProtocolVersion::PTPv1] {
            let state = setup_test_state();
            let mut follower = AheadFollower::new(&state, version);

            let (id, received) = follower.delay_req();
            follower.pass_micros(50);
            let sent = follower.sync(7);
            assert!(!follower.is_near_leader(), "{version:?}");
            follower.follow_up(7, sent);
            let ahead = follower.ahead();
            assert!(follower.is_near_leader(), "{version:?}: {ahead}");

            follower.pass_micros(50);
            assert!(!follower.delay_resp(id, received), "{version:?}");
            assert_eq!(follower.ahead(), ahead, "{version:?}");

            follower.assert_follows_on();
        }
    }

    /// IDN change 16: a Sync that arrived before the step, its Follow_Up after it.
    #[test]
    fn test_follow_up_after_step_does_not_step_again() {
        for version in [ProtocolVersion::PTPv2, ProtocolVersion::PTPv1] {
            let state = setup_test_state();
            let mut follower = AheadFollower::new(&state, version);

            let (id, received) = follower.delay_req();
            follower.pass_micros(50);
            let sent = follower.sync(7);
            assert!(!follower.is_near_leader(), "{version:?}");
            follower.delay_resp(id, received);
            let ahead = follower.ahead();
            assert!(follower.is_near_leader(), "{version:?}: {ahead}");

            follower.pass_micros(50);
            assert!(!follower.follow_up(7, sent), "{version:?}");
            assert_eq!(follower.ahead(), ahead, "{version:?}");

            follower.assert_follows_on();
        }
    }
}
