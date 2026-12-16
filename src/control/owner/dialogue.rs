//! A Brain stream stays open across tool calls. Both the initiating Brain and
//! a local confirmer can receive the final outcome of a reviewed action.
use futures::{FutureExt, stream};

use super::*;

const DEFERRED_LIMIT: usize = 256;
const MAX_QUEUED_UPDATES: usize = 8;
const MAX_TOTAL_QUEUED: usize = 32;
const MAX_PENDING_FEEDBACK: usize = 64;
const MAX_PENDING_AUDIO: usize = 64;

#[derive(Default)]
pub(super) struct Destination {
    pub caller: Option<Reply<ResultMsg>>,
    pub command_id: Option<String>,
    pub command_reply: Option<Reply<()>>,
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

pub(super) enum BrainStep {
    Event(BrainEvent),
    // Reserve the rejected call's place in the ordered response stream.
    Reject(Envelope),
}

impl BrainStep {
    fn envelope(&self) -> Option<&Envelope> {
        match self {
            Self::Event(BrainEvent::Update { envelope, .. }) | Self::Reject(envelope) => {
                Some(envelope)
            }
            _ => None,
        }
    }
}

pub(super) struct Dialogue {
    events: stream::Peekable<stream::Fuse<Output<BrainEvent>>>,
    deferred: VecDeque<BrainStep>,
    pending_feedback: VecDeque<BrainInput>,
    pending_audio: VecDeque<Vec<i16>>,
    finishing: bool,
    eof: bool,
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

    fn defer(&mut self, event: BrainEvent) -> Result<(), String> {
        if self.deferred.len() == DEFERRED_LIMIT {
            // Stopping reads here could hide a withdrawal behind a full queue.
            return Err(ModelError::Protocol(
                "Too many queued events while waiting for the desktop".into(),
            )
            .to_string());
        }
        if let BrainEvent::Update { envelope, update } = &event {
            let waiting = self
                .deferred
                .iter()
                .filter(|entry| entry.envelope().is_some());
            if waiting.clone().count() >= MAX_TOTAL_QUEUED {
                return Err("Too many queued updates".into());
            }
            if waiting
                .filter(|entry| matches!(entry, BrainStep::Event(_)))
                .count()
                >= MAX_QUEUED_UPDATES
            {
                if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
                    self.deferred.push_back(BrainStep::Reject(envelope.clone()));
                }
                return Ok(());
            }
        }
        self.deferred.push_back(BrainStep::Event(event));
        Ok(())
    }

    fn prune(&mut self, envelope: &Envelope, live: bool) -> bool {
        let before = self.deferred.len();
        self.deferred.retain(|entry| {
            !entry.envelope().is_some_and(|queued| {
                queued.command_id == envelope.command_id
                    && (live
                        || (queued.session_id == envelope.session_id
                            && queued.generation_id == envelope.generation_id
                            && queued.scene_revision == envelope.scene_revision
                            && (queued.observation_id.is_none()
                                || envelope.observation_id.is_none()
                                || queued.observation_id == envelope.observation_id)))
            })
        });
        self.deferred.len() < before
    }

    pub async fn next_event(
        &mut self,
        has_job: bool,
        reviewing: bool,
        busy: bool,
    ) -> Result<BrainStep, String> {
        loop {
            let has_deferred_audio = self
                .deferred
                .iter()
                .any(|step| matches!(step, BrainStep::Event(BrainEvent::Audio(_))));
            let can_drain = !reviewing
                && ((!has_job && !self.deferred.is_empty())
                    || matches!(
                        self.deferred.front(),
                        Some(BrainStep::Event(BrainEvent::Audio(_)))
                    ));
            // Give a self-waking transport another poll before dispatching a
            // queued action. A withdrawal may be waiting behind a cooperative yield.
            let incoming = tokio::select! {
                biased;
                event = self.events.next(), if !self.eof => event,
                _ = tokio::task::yield_now(), if can_drain => {
                    if !tokio::task::coop::has_budget_remaining() {
                        continue;
                    }
                    return Ok(self.deferred.pop_front().unwrap());
                }
                else => return std::future::pending().await,
            };
            let Some(event) = incoming else {
                self.eof = true;
                self.pending_audio.clear();
                return Ok(BrainStep::Event(BrainEvent::Finished));
            };
            let event = event.map_err(|error| error.to_string())?;
            match &event {
                BrainEvent::Interrupted => {}
                BrainEvent::Update {
                    envelope,
                    update: Update::Cancelled(reason),
                } => {
                    // A withdrawal for a queued call must not reach barge_in:
                    // the active job, playback, review and siblings are unrelated.
                    if self.prune(envelope, reason == Update::LIVE_TOOL_CANCELLED) {
                        // Finished can precede the last job's result. Once that job
                        // drains, this withdrawal can be the last event of the turn.
                        if !busy && self.finishing && self.idle() {
                            return Ok(BrainStep::Event(BrainEvent::Finished));
                        }
                        continue;
                    }
                }
                BrainEvent::Finished => {}
                _ => {
                    self.finishing = false;
                    let defer = match event {
                        BrainEvent::Update {
                            update: Update::Ready(Action::Stop),
                            ..
                        } => reviewing,
                        BrainEvent::Update { .. } | BrainEvent::TextDelta(_) => {
                            busy || !self.deferred.is_empty()
                        }
                        BrainEvent::Audio(_) => reviewing || has_deferred_audio,
                        BrainEvent::Finished | BrainEvent::Interrupted => false,
                    };
                    if defer {
                        self.defer(event)?;
                        continue;
                    }
                }
            }
            return Ok(BrainStep::Event(event));
        }
    }

    pub fn backlogged(&self) -> Option<mpsc::Sender<BrainInput>> {
        (!self.pending_feedback.is_empty() || !self.pending_audio.is_empty())
            .then(|| self.input.clone())
    }

    pub fn flush_input(&mut self) {
        while let Ok(slot) = self.input.try_reserve() {
            let Some(item) = self
                .pending_feedback
                .pop_front()
                .or_else(|| self.pending_audio.pop_front().map(BrainInput::Audio))
            else {
                break;
            };
            slot.send(item);
        }
        if self.input.is_closed() {
            self.pending_feedback.clear();
            self.pending_audio.clear();
        }
    }

    fn send_audio(&mut self, pcm: Vec<i16>) {
        if self.pending_audio.len() == MAX_PENDING_AUDIO {
            self.pending_audio.pop_front();
        }
        self.pending_audio.push_back(pcm);
        self.flush_input();
    }

    fn idle(&self) -> bool {
        self.deferred.is_empty() && self.pending_feedback.is_empty()
    }

    // Idle speech has priority. If the previous stream is already finished,
    // apply the onset gate to this PCM instead of sending it to a retiring turn.
    fn finished_now(&mut self) -> bool {
        self.idle()
            && (self.finishing
                || matches!(
                    std::pin::Pin::new(&mut self.events).peek().now_or_never(),
                    Some(None | Some(Ok(BrainEvent::Finished)))
                ))
    }
}

/// A barge-in cancels the reply, but the recognizer still owns the new utterance.
pub(super) struct Microphone {
    pub events: Output<SpeechEvent>,
    onset: SpeechOnset,
    _cancel: tokio_util::sync::DropGuard,
}

impl Owner {
    pub(super) async fn command(&mut self, text: String, reply: Option<Reply<()>>) {
        let instant = self
            .desktop
            .capabilities()
            .capture
            .then(|| instant::parse(&text))
            .flatten();
        let error = if matches!(self.status.state, Terminated | Paused | Reviewing) {
            Some(ControlError::Blocked(self.status.state))
        } else if text.trim().is_empty() {
            Some(ControlError::InvalidRequest("Empty command".into()))
        } else {
            instant.as_ref().and_then(|update| self.input_error(update))
        };
        if let Some(error) = error {
            if let Some(reply) = reply {
                let _ = reply.send(Err(error));
            }
            return;
        }
        let mut mic = self.speech.take();
        if let Some(microphone) = &mut mic {
            microphone.onset = SpeechOnset::default();
        }
        if let Err(error) = self.interrupt(Running).await {
            if let Some(reply) = reply {
                let _ = reply.send(Err(error));
            }
            return;
        }
        self.speech = mic;
        if self.speech.is_none() {
            self.listen();
        }
        let Some(update) = instant else {
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        self.submit_instant(update, reply).await;
    }

    pub(super) async fn submit_instant(&mut self, update: Update, reply: Option<Reply<()>>) {
        self.instant_turn = true;
        self.submit(
            Envelope {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                seq: self.status.next_seq,
                command_id: format!("instant-{}", self.status.next_seq),
                observation_id: self.status.observation_id,
                scene_revision: self.status.scene_revision,
            },
            update,
            Destination {
                command_reply: reply,
                ..Destination::default()
            },
        )
        .await;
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
            events: events.fuse().peekable(),
            pending_feedback: VecDeque::new(),
            pending_audio: VecDeque::new(),
            finishing: false,
            eof: false,
            deferred: VecDeque::new(),
            opening_generation: self.status.generation_id,
            _cancel: cancel,
            deadline,
        });
    }

    async fn stop_playback(&mut self) {
        self.audio_queue.clear();
        self.playback = None;
        if let Some(audio) = &self.audio
            && let Err(error) = audio.flush_playback().await
        {
            self.report_error(error);
        }
    }

    async fn barge_in(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            if let Some(brain) = &mut self.dialogue {
                brain.deferred.clear();
            }
            self.stop_playback().await;
            return;
        }
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            brain.pending_feedback.clear();
            brain.finishing = false;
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

    pub(super) fn respond(
        &mut self,
        reply: Destination,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        if let (Some(command_id), Some(brain)) = (reply.command_id, &mut self.dialogue)
            && !brain.eof
            && !brain.input.is_closed()
        {
            let result = match &result {
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            brain
                .pending_feedback
                .push_back(BrainInput::ToolResult { command_id, result });
            if let Some(observation) = self.last.clone() {
                brain.pending_feedback.push_back(BrainInput::Observation {
                    observation,
                    scene_revision: self.status.scene_revision,
                });
            }
            brain.flush_input();
        }
        if let Some(caller) = reply.caller {
            let _ = caller.send(result);
        } else if reply.command_reply.is_some() || (self.instant_turn && self.pending.is_none()) {
            let outcome = result.and_then(|msg| match msg {
                ResultMsg::Failed(reason) => Err(ControlError::InvalidRequest(reason)),
                ResultMsg::Nack { reason, .. } if self.pending.is_none() => {
                    Err(ControlError::InvalidRequest(reason))
                }
                _ => Ok(()),
            });
            if let Some(caller) = reply.command_reply {
                let _ = caller.send(outcome);
            } else if let Err(error) = outcome {
                self.report_error(error);
            }
        }
    }

    async fn brain_error(&mut self, error: impl std::fmt::Display) {
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            self.dialogue = None;
            self.stop_playback().await;
            self.report_error(error);
        } else {
            self.pause_with_error(error).await;
        }
    }

    pub(super) async fn brain_event(&mut self, step: Result<BrainStep, String>) {
        let event = match step {
            Ok(BrainStep::Event(event)) => event,
            Ok(BrainStep::Reject(envelope)) => {
                self.respond(
                    Destination {
                        command_id: Some(envelope.command_id),
                        ..Destination::default()
                    },
                    Ok(self.nack("Too many queued updates")),
                );
                return;
            }
            Err(error) => {
                self.brain_error(error).await;
                return;
            }
        };
        match event {
            BrainEvent::Update {
                mut envelope,
                update,
            } => {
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
                        if self.job.is_none()
                            || self.active_command.as_ref() == Some(&envelope.command_id)
                        {
                            self.barge_in().await;
                        }
                        return;
                    }
                }
                let command_id = (!matches!(
                    update,
                    Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_)
                ))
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
            BrainEvent::Audio(pcm) => {
                if self.audio.is_none() {
                    return;
                }
                let queued_samples: usize = self.audio_queue.iter().map(Vec::len).sum();
                if self.audio_queue.len() >= MAX_AUDIO_CHUNKS
                    || queued_samples.saturating_add(pcm.len()) > MAX_AUDIO_SAMPLES
                {
                    self.brain_error("Too many queued audio chunks").await;
                    return;
                }
                self.audio_queue.push_back(pcm);
                if self.playback.is_none() {
                    self.start_playback();
                }
            }
            BrainEvent::Finished => self.dialogue.as_mut().unwrap().finishing = true,
            BrainEvent::Interrupted => self.barge_in().await,
            BrainEvent::TextDelta(text) => {
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }

    pub(super) fn start_playback(&mut self) {
        if let (Some(pcm), Some(audio)) = (self.audio_queue.pop_front(), self.audio.clone()) {
            self.playback = Some(Box::pin(async move { audio.play_24k(pcm).await }));
        }
    }

    pub(super) fn draining_audio(&self) -> bool {
        self.dialogue
            .as_ref()
            .is_some_and(|brain| brain.finishing && brain.idle())
            && self.job.is_none()
            && self.pending.is_none()
            && self.playback.is_none()
            && self.speech.is_some()
            && self.audio.as_ref().is_some_and(|audio| audio.is_playing())
    }

    pub(super) async fn finish_if_idle(&mut self) -> bool {
        if let Some(brain) = &self.dialogue {
            if brain.pending_feedback.len() > MAX_PENDING_FEEDBACK {
                self.brain_error("Too many pending responses").await;
                return false;
            }
            if !brain.finishing || !brain.idle() {
                return false;
            }
        } else if !self.instant_turn {
            return false;
        }
        if self.job.is_some() || self.pending.is_some() || self.playback.is_some() {
            return false;
        }
        if self.draining_audio() {
            return true;
        }
        if self.dialogue.is_some() {
            // The recognizer owns the next utterance, even as the old turn ends.
            let microphone = self.speech.take();
            self.retire_generation();
            self.speech = microphone;
        } else if self.instant_turn {
            self.status.generation_id += 1;
            self.repeats.reset();
        }
        self.instant_turn = false;
        if self.speech.is_some() {
            self.status.state = Listening;
        } else {
            self.status.state = Ready;
            self.listen();
        }
        let _ = self.present().await;
        false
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
            onset: SpeechOnset::default(),
            events: self.models.speech.open(ctx, pcm),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(super) async fn speech_event(&mut self, event: Option<Result<SpeechEvent, ModelError>>) {
        let prompt = match event {
            Some(Ok(SpeechEvent::Final(text))) if !text.trim().is_empty() => {
                if self.status.state == Running
                    || (self.desktop.capabilities().capture && instant::parse(&text).is_some())
                {
                    self.command(text, None).await;
                    return;
                }
                BrainInput::Text(text)
            }
            Some(Ok(SpeechEvent::Audio(pcm))) if self.models.capabilities.brain_audio_input => {
                let audio_playing = self.audio.as_ref().is_some_and(|audio| audio.is_playing());
                if self.job.is_none()
                    && self.playback.is_none()
                    && !audio_playing
                    && let Some(brain) = &mut self.dialogue
                    && brain.finished_now()
                {
                    brain.finishing = true;
                    let _ = self.finish_if_idle().await;
                }
                if let Some(brain) = &mut self.dialogue
                    && !brain.eof
                {
                    brain.send_audio(pcm);
                    return;
                }
                let gate = &mut self.speech.as_mut().unwrap().onset;
                if audio_playing {
                    *gate = SpeechOnset::default();
                    return;
                }
                let Some(onset) = gate.push(pcm) else {
                    return;
                };
                if self.dialogue.is_some() {
                    let microphone = self.speech.take();
                    if self.interrupt(Running).await.is_err() {
                        return;
                    }
                    self.speech = microphone;
                }
                BrainInput::Audio(onset)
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

/// Measure consecutive 10 ms windows in samples, independent of capture packet size,
/// against an adaptive ambient floor. Keep the preceding 300 ms as well so the attack
/// of a quiet word isn't clipped.
struct SpeechOnset {
    recent: VecDeque<i16>,
    voiced: usize,
    energy: u64,
    bg_samples: usize,
    bg_energy: u64,
    floor: f64,
}

impl Default for SpeechOnset {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            voiced: 0,
            energy: 0,
            bg_samples: 0,
            bg_energy: 0,
            floor: Self::MIN_FLOOR,
        }
    }
}

impl SpeechOnset {
    const WINDOW: usize = 160;
    const ONSET: usize = 4_800;
    const PREROLL: usize = 4_800;
    const MIN_FLOOR: f64 = 160.0;
    const MAX_FLOOR: f64 = 512.0;

    fn push(&mut self, pcm: Vec<i16>) -> Option<Vec<i16>> {
        let mut samples = pcm.into_iter();
        while let Some(sample) = samples.next() {
            self.recent.push_back(sample);
            let sq = u64::from(sample.unsigned_abs()).pow(2);
            self.bg_samples += 1;
            self.bg_energy += sq;
            if self.bg_samples == Self::WINDOW {
                let bg_rms = (self.bg_energy as f64 / Self::WINDOW as f64).sqrt();
                if bg_rms < 3.0 * self.floor || bg_rms <= Self::MAX_FLOOR {
                    let alpha = if bg_rms > self.floor { 0.40 } else { 0.05 };
                    self.floor = (self.floor + alpha * (bg_rms - self.floor))
                        .clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
                }
                self.bg_samples = 0;
                self.bg_energy = 0;
            }
            let thresh = 3.0 * self.floor;
            let amplitude = f64::from(sample.unsigned_abs());
            if self.voiced != 0 || amplitude >= thresh {
                self.voiced += 1;
                self.energy += sq;
                if self.voiced.is_multiple_of(Self::WINDOW) {
                    let rms = (self.energy as f64 / Self::WINDOW as f64).sqrt();
                    if rms < thresh {
                        self.voiced = 0;
                    }
                    self.energy = 0;
                }
            }
            let keep = Self::PREROLL + self.voiced;
            if self.recent.len() > keep {
                self.recent.drain(..self.recent.len() - keep);
            }
            if self.voiced == Self::ONSET {
                self.voiced = 0;
                self.energy = 0;
                return Some(self.recent.drain(..).chain(samples).collect());
            }
        }
        None
    }
}
