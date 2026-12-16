//! A Brain stream stays open across tool calls. Both the initiating Brain and
//! a local confirmer can receive the final outcome of a reviewed action.
use std::collections::VecDeque;

use futures::stream;

use super::*;

const DEFERRED_LIMIT: usize = 256;

#[derive(Default)]
pub(super) struct Destination {
    pub caller: Option<Reply<ResultMsg>>,
    pub command_id: Option<String>,
    pub queued: Duration,
}

impl From<Reply<ResultMsg>> for Destination {
    fn from(caller: Reply<ResultMsg>) -> Self {
        Self {
            caller: Some(caller),
            ..Self::default()
        }
    }
}

pub(super) struct Dialogue {
    events: stream::Fuse<Output<BrainEvent>>,
    deferred: VecDeque<Result<BrainEvent, ModelError>>,
    opening_generation: u64,
    pub deadline: Instant,
    pub input: mpsc::Sender<BrainInput>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Dialogue {
    fn bind_turn(&self, envelope: &mut Envelope, status: &ControlStatus) {
        // The stream keeps its opening Ctx across interruptions. Rebind only
        // that stream's updates, retaining any explicit frame/scene checks.
        if envelope.generation_id == self.opening_generation
            && self.opening_generation != status.generation_id
        {
            envelope.generation_id = status.generation_id;
            if envelope.observation_id.is_none() && envelope.scene_revision == 0 {
                envelope.scene_revision = status.scene_revision;
            }
        }
    }

    pub async fn next_event(&mut self, busy: bool) -> Option<Result<BrainEvent, ModelError>> {
        if !busy {
            if let Some(event) = self.deferred.pop_front() {
                return Some(event);
            }
            return self.events.next().await;
        }
        // Store ordinary events before the next await. The owner's select can
        // drop this future at any time while polling a job or the local HUD.
        while let Some(event) = self.events.next().await {
            match &event {
                Err(_) | Ok(BrainEvent::Interrupted) => return Some(event),
                Ok(BrainEvent::Update {
                    envelope,
                    update: Update::Cancelled(reason),
                }) => {
                    let before = self.deferred.len();
                    // A different tool may be under review or running while this one is queued.
                    self.deferred.retain(|queued| {
                        !matches!(queued, Ok(BrainEvent::Update { envelope: other, .. })
                            if other.command_id == envelope.command_id)
                    });
                    // A live cancellation for a queued call that never started should not
                    // disturb ongoing playback, sibling queued calls, or an active review.
                    if reason == Update::LIVE_TOOL_CANCELLED && self.deferred.len() < before {
                        continue;
                    }
                    return Some(event);
                }
                _ if self.deferred.len() == DEFERRED_LIMIT => {
                    // Stopping reads here could hide a withdrawal behind a full queue.
                    return Some(Err(ModelError::Protocol(
                        "Too many queued events while waiting for the desktop".into(),
                    )));
                }
                _ => self.deferred.push_back(event),
            }
        }
        // EOF waits for the current job and any deferred events to drain.
        std::future::pending().await
    }
}

/// A barge-in cancels the reply, but the recognizer still owns the new utterance.
pub(super) struct Microphone {
    pub events: Output<SpeechEvent>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Owner {
    pub(super) async fn command(&mut self, text: String, reply: Option<Reply<()>>) {
        let error = if matches!(self.status.state, Terminated | Paused | Reviewing) {
            ControlError::Blocked(self.status.state)
        } else if text.trim().is_empty() {
            ControlError::InvalidRequest("Empty command".into())
        } else if let Err(error) = self.interrupt(Running).await {
            error
        } else {
            self.listen();
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn prepare_brain(&mut self, input: BrainInput, reply: Option<Reply<()>>) {
        let mut work = self.work();
        let request = self.config.capture.clone();
        let scene = self.scene();
        self.active_command = None;
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present(scene)).await?;
                if work.desktop.capabilities().capture {
                    work.capture(request).await?;
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(reply, result))
        }));
    }

    fn stream_context(&self) -> Ctx {
        let mut ctx = self.context(CancellationToken::new());
        if self.models.capabilities.brain_audio_input {
            // The transport takes a fixed Instant. For duplex streams only the
            // owner can enforce the renewable turn deadline, so park that timer
            // beyond the session lifetime. Dropping either stream cancels it.
            ctx.deadline = Instant::now() + Duration::from_secs(u32::MAX.into());
        }
        ctx
    }

    pub(super) fn open_brain(&mut self, prompt: BrainInput) {
        let (input, mut rx) = mpsc::channel(128);
        let _ = input.try_send(prompt);
        if let Some(observation) = self.last.clone() {
            let _ = input.try_send(BrainInput::Observation {
                observation,
                scene_revision: self.status.scene_revision,
            });
        }
        let ctx = self.stream_context();
        let cancel = ctx.cancellation_token.clone().drop_guard();
        let deadline = Instant::now() + self.config.model_timeout;
        let events = self
            .models
            .brain
            .open(ctx, stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed());
        self.dialogue = Some(Dialogue {
            input,
            events: events.fuse(),
            deferred: VecDeque::new(),
            opening_generation: self.status.generation_id,
            _cancel: cancel,
            deadline,
        });
    }

    async fn barge_in(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            if let Some(brain) = &mut self.dialogue {
                brain.deferred.clear();
            }
            return;
        }
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            if self.interrupt(Running).await.is_ok() {
                brain.deadline = Instant::now() + self.config.model_timeout;
                self.dialogue = Some(brain);
                self.speech = microphone;
                if let Err(error) = self.present().await {
                    self.pause_with_error(error).await;
                }
            }
            return;
        }
        self.interrupt_speech().await;
    }

    async fn interrupt_speech(&mut self) {
        // Local STT owns the start of the next utterance, even after closing
        // the previous HTTP brain.
        let microphone = self.speech.take();
        let state = if microphone.is_some() {
            Listening
        } else {
            Ready
        };
        if self.interrupt(state).await.is_ok() {
            self.speech = microphone;
        }
    }

    pub(super) fn respond(&self, reply: Destination, mut result: Result<ResultMsg, ControlError>) {
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        if let (Some(command_id), Some(brain)) = (reply.command_id, &self.dialogue) {
            let result = match &result {
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            let _ = brain
                .input
                .try_send(BrainInput::ToolResult { command_id, result });
            if let Some(observation) = self.last.clone() {
                let _ = brain.input.try_send(BrainInput::Observation {
                    observation,
                    scene_revision: self.status.scene_revision,
                });
            }
        }
        if let Some(caller) = reply.caller {
            let _ = caller.send(result);
        }
    }

    pub(super) async fn brain_event(&mut self, event: Option<Result<BrainEvent, ModelError>>) {
        match event {
            Some(Ok(BrainEvent::Update {
                mut envelope,
                update,
            })) => {
                if let Some(brain) = &self.dialogue {
                    brain.bind_turn(&mut envelope, &self.status);
                }
                if let Update::Cancelled(reason) = &update {
                    if let Some(pending) = &mut self.pending {
                        pending.withdraw(Some(&envelope.command_id));
                        return;
                    }
                    if reason == Update::LIVE_TOOL_CANCELLED
                        && self.models.capabilities.brain_audio_input
                    {
                        self.status.next_seq += 1;
                        // Only barge in if the cancelled call is currently running or nothing is
                        // active; a targeted cancellation for a queued call already pruned it.
                        if self.job.is_none()
                            || self.active_command.as_deref() == Some(envelope.command_id.as_str())
                        {
                            self.barge_in().await;
                        }
                        return;
                    }
                }
                let command_id = (!matches!(update, Update::Begin(_) | Update::Delta(_)))
                    .then(|| envelope.command_id.clone());
                self.submit(
                    envelope,
                    update,
                    Destination {
                        command_id,
                        ..Destination::default()
                    },
                )
                .await;
            }
            Some(Ok(BrainEvent::Audio(pcm))) => {
                if let Some(audio) = self.audio.clone() {
                    self.playback = Some(Box::pin(async move { audio.play_24k(pcm).await }));
                }
            }
            Some(Ok(BrainEvent::Finished)) | None => {
                // Keep an active microphone/recognizer intact so mid-utterance audio or
                // post-rollover continuations are not lost when the previous reply ends.
                let microphone = self.speech.take();
                self.retire_generation();
                self.status.state = Ready;
                if let Some(microphone) = microphone {
                    self.speech = Some(microphone);
                    self.status.state = Listening;
                } else {
                    self.listen();
                }
                let _ = self.present().await;
            }
            Some(Err(error)) => {
                if let Some(pending) = &mut self.pending {
                    pending.withdraw(None);
                    self.dialogue = None;
                    self.report_error(error);
                } else {
                    self.pause_with_error(error).await;
                }
            }
            Some(Ok(BrainEvent::Interrupted)) => {
                self.barge_in().await;
            }
            Some(Ok(BrainEvent::TextDelta(text))) => {
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }
}

impl Owner {
    pub(in crate::control) fn listen(&mut self) {
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input;
        let events = self.events.clone();
        let pcm = audio
            .capture_16k()
            .inspect(move |chunk| {
                if let Err(error) = chunk {
                    tracing::warn!("Microphone stopped. {error}");
                    let _ = events.send(SessionEvent::Error(error.to_string()));
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .filter_map(move |chunk| {
                // A duplex adapter distinguishes speaker echo from near-end speech.
                futures::future::ready(chunk.ok().filter(|_| duplex || !audio.is_playing()))
            })
            .boxed();
        let ctx = self.context(CancellationToken::new());
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            events: self.models.speech.open(ctx, pcm),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(super) async fn speech_event(&mut self, event: Option<Result<SpeechEvent, ModelError>>) {
        let prompt = match event {
            Some(Ok(SpeechEvent::Final(text))) if !text.trim().is_empty() => {
                if self.status.state == Running {
                    self.command(text, None).await;
                    return;
                }
                BrainInput::Text(text)
            }
            Some(Ok(SpeechEvent::Audio(pcm))) if self.models.capabilities.brain_audio_input => {
                let input = BrainInput::Audio(pcm);
                if let Some(brain) = &self.dialogue {
                    let _ = brain.input.try_send(input);
                    return;
                }
                if self.audio.as_ref().is_some_and(|audio| audio.is_playing()) {
                    return;
                }
                input
            }
            Some(Ok(SpeechEvent::SpeechStarted)) if self.status.state == Running => {
                self.interrupt_speech().await;
                return;
            }
            Some(Err(ModelError::DeadlineExceeded)) => {
                self.speech = None;
                self.listen();
                return;
            }
            None | Some(Err(_)) => {
                if let Some(Err(error)) = event {
                    tracing::warn!("Voice input stopped. {error}");
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
                return;
            }
            _ => return,
        };
        self.status.state = Running;
        self.prepare_brain(prompt, None);
    }
}
