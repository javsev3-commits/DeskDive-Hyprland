//! One request per user turn or completed group of tool results. A new client
//! owns its own history, so switching provider or thinking mode cannot mix turns.
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    Brain, BrainEvent, BrainInput, Ctx, Input, ModelError, Output, ProfileConfig, anthropic,
    deepseek, media, ollama, openai_compat, tools,
    transport::{Events, Records, Transport, invalid_response, output},
};
use crate::control::Update;

#[derive(Clone)]
enum Protocol {
    DeepSeek(deepseek::Mode),
    OpenAI,
    Anthropic,
    Ollama,
}

impl Protocol {
    fn image_limit(&self) -> u32 {
        match self {
            Self::DeepSeek(_) => 512,
            Self::OpenAI | Self::Anthropic | Self::Ollama => 1024,
        }
    }

    fn image_detail(&self) -> &'static str {
        match self {
            Self::DeepSeek(_) => "low",
            _ => "auto",
        }
    }

    fn attach_image(&self, turn: &mut Vec<Value>, data: String) -> Result<(), ModelError> {
        let last = turn.last_mut().ok_or_else(invalid_response)?;
        let part = match self {
            Self::Ollama => {
                last["images"] = json!([data]);
                return Ok(());
            }
            Self::Anthropic => json!({"type":"image","source":{
                "type":"base64","media_type":"image/jpeg","data":data
            }}),
            Self::DeepSeek(_) | Self::OpenAI => json!({"type":"image_url","image_url":{
                "url":format!("data:image/jpeg;base64,{data}"),"detail":self.image_detail()
            }}),
        };
        // Chat Completions only permits text on tools, while DeepSeek
        // supports an image part directly alongside the tool result.
        if matches!(self, Self::OpenAI) && last["role"] == "tool" {
            turn.push(json!({"role":"user","content":[part]}));
        } else if let Some(blocks) = last["content"].as_array_mut() {
            blocks.push(part);
        } else {
            let text = last["content"].take();
            last["content"] = json!([{"type":"text","text":text},part]);
        }
        Ok(())
    }

    fn prune_images(&self, messages: &mut [Value]) {
        const OMITTED: &str = "[prior screenshot omitted]";
        for message in messages {
            match self {
                Self::DeepSeek(_) | Self::OpenAI => {
                    if let Some(Value::Array(blocks)) = message.get_mut("content") {
                        let before = blocks.len();
                        blocks.retain(|part| part["type"] != "image_url");
                        if blocks.len() < before && blocks.is_empty() {
                            message["content"] = json!(OMITTED);
                        } else if let [part] = blocks.as_mut_slice()
                            && part["type"] == "text"
                            && part["text"].is_string()
                        {
                            message["content"] = part["text"].take();
                        }
                    }
                }
                Self::Anthropic => {
                    if let Some(Value::Array(blocks)) = message.get_mut("content") {
                        let before = blocks.len();
                        blocks.retain(|part| part["type"] != "image");
                        if blocks.len() < before && blocks.is_empty() {
                            blocks.push(json!({"type":"text","text":OMITTED}));
                        }
                    }
                }
                Self::Ollama => {
                    if let Some(object) = message.as_object_mut() {
                        object.remove("images");
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Chat {
    protocol: Protocol,
    transport: Transport,
    model: String,
    transcripts: Arc<TranscriptStore>,
}

#[derive(Default)]
struct TranscriptStore {
    sessions: Mutex<HashMap<String, Arc<Mutex<Transcript>>>>,
}

#[derive(Default)]
struct Transcript {
    messages: Vec<Value>,
    pending: Vec<Call>,
    results: Vec<Value>,
    scene: tools::Scene,
    seq: u64,
    generation: Option<u64>,
    completed: usize,
}

#[derive(Default)]
pub(super) struct Reply {
    pub text: String,
    pub reasoning: Option<String>,
    pub calls: BTreeMap<u64, Call>,
}

#[derive(Default)]
pub(super) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl Call {
    pub fn args(&self) -> Result<Value, ModelError> {
        serde_json::from_str(&self.arguments).map_err(|_| invalid_response())
    }
}

impl Transcript {
    fn enter(&mut self, generation: u64) -> Result<(), ModelError> {
        if self
            .generation
            .is_some_and(|previous| previous > generation)
        {
            return Err(ModelError::Cancelled);
        }
        if self.generation != Some(generation) {
            // A takeover invalidates unanswered tools. Never replay half a tool exchange.
            self.messages.truncate(self.completed);
            self.pending.clear();
            self.results.clear();
            self.generation = Some(generation);
            self.scene.observation_id = None;
            self.scene.revision = 0;
        }
        Ok(())
    }

    fn tool_results(
        &mut self,
        protocol: &Protocol,
        id: String,
        result: Value,
    ) -> Result<Option<Vec<Value>>, ModelError> {
        let next = self
            .pending
            .get(self.results.len())
            .filter(|call| call.id == id)
            .ok_or_else(|| ModelError::Protocol("Unexpected tool result".into()))?;
        let answer = match protocol {
            Protocol::Anthropic => {
                json!({"type":"tool_result","tool_use_id":next.id,"content":result.to_string()})
            }
            Protocol::Ollama => {
                json!({"role":"tool","tool_name":next.name,"content":result.to_string()})
            }
            _ => json!({"role":"tool","tool_call_id":next.id,"content":result.to_string()}),
        };
        if self.results.len() + 1 < self.pending.len() {
            self.results.push(answer);
            return Ok(None);
        }
        let mut answers = self.results.clone();
        answers.push(answer);
        if matches!(protocol, Protocol::Anthropic) {
            answers = vec![json!({"role":"user","content":answers})];
        }
        Ok(Some(answers))
    }
}

impl Chat {
    pub(super) fn new(profile: &ProfileConfig, api_key: Option<&str>) -> Result<Self, ModelError> {
        let (protocol, model) = match profile.adapter.as_str() {
            "deepseek-chat" => (
                Protocol::DeepSeek(deepseek::Mode::new(profile)),
                "deepseek-flash",
            ),
            "openai-compat" => (Protocol::OpenAI, "gpt-4o-mini"),
            "cerebras" => (Protocol::OpenAI, "gpt-oss-120b"),
            "anthropic" => (Protocol::Anthropic, "claude-sonnet-4-5"),
            "ollama" => (Protocol::Ollama, "llama3.2"),
            _ => return Err(ModelError::Config("Unknown brain adapter".into())),
        };
        let header = if matches!(protocol, Protocol::Anthropic) {
            "x-api-key"
        } else {
            "authorization"
        };
        let transport = Transport::new(profile.endpoint_url()?, api_key, header)?;
        if transport.websocket() {
            return Err(ModelError::Config(
                "Chat completion requires an HTTP endpoint".into(),
            ));
        }
        Ok(Self {
            protocol,
            transport,
            model: profile.model.as_deref().unwrap_or(model).to_owned(),
            transcripts: Arc::default(),
        })
    }

    async fn complete(
        &self,
        messages: &[Value],
        turn: &[Value],
        events: &Events<BrainEvent>,
    ) -> Result<Reply, ModelError> {
        let mut payload = json!({
            "model":self.model, "stream":true,
            "messages":messages.iter().chain(turn).collect::<Vec<_>>(),
        });
        if let Protocol::DeepSeek(mode) = &self.protocol {
            mode.configure(&mut payload);
        }
        let request = match self.protocol {
            Protocol::Anthropic => anthropic::request(&self.transport, payload),
            _ => {
                payload["tools"] = Value::Array(
                    tools::declarations()
                        .into_iter()
                        .map(|f| json!({"type":"function","function":f}))
                        .collect(),
                );
                let path = if matches!(self.protocol, Protocol::Ollama) {
                    "/api/chat"
                } else {
                    "/chat/completions"
                };
                self.transport.post(path).json(&payload)
            }
        };
        let mut records = Records::send(request).await?;
        let mut reply = Reply::default();
        while let Some(record) = records.next().await? {
            let offset = reply.text.len();
            let complete = match self.protocol {
                Protocol::Anthropic => anthropic::absorb(&mut reply, &record)?,
                Protocol::Ollama => ollama::absorb(&mut reply, &record)?,
                _ => openai_compat::absorb(&mut reply, &record)?,
            };
            if reply.text.len() > offset {
                events
                    .emit(BrainEvent::TextDelta(reply.text[offset..].to_owned()))
                    .await?;
            }
            if complete {
                return Ok(reply);
            }
        }
        if records.done && (!reply.text.is_empty() || !reply.calls.is_empty()) {
            return Ok(reply);
        }
        Err(ModelError::Protocol(
            "Chat stream ended before completion".into(),
        ))
    }

    async fn respond(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        turn: Vec<Value>,
        scene: tools::Scene,
        has_new_image: bool,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let pruned = has_new_image.then(|| {
            let mut messages = history.messages.clone();
            self.protocol.prune_images(&mut messages);
            messages
        });
        let reply = self
            .complete(
                pruned.as_deref().unwrap_or(&history.messages),
                &turn,
                events,
            )
            .await?;
        let mut assistant = match self.protocol {
            Protocol::Anthropic => anthropic::assistant(&reply)?,
            Protocol::Ollama => ollama::assistant(&reply)?,
            _ => openai_compat::assistant(&reply),
        };
        if let Protocol::DeepSeek(mode) = &self.protocol {
            mode.remember(&mut assistant, reply.reasoning)?;
        }
        // Validate the whole batch before publishing any action. Indices, not
        // network fragment order, define the serialized command order.
        let calls: Vec<Call> = reply.calls.into_values().collect();
        let mut updates = Vec::<Update>::new();
        for (index, call) in calls.iter().enumerate() {
            if call.id.is_empty() || calls[..index].iter().any(|prior| prior.id == call.id) {
                return Err(invalid_response());
            }
            updates.push(tools::update(&call.name, call.args()?)?);
        }
        history.scene = scene;
        if let Some(pruned) = pruned {
            history.messages = pruned;
        }
        history.messages.extend(turn);
        history.messages.push(assistant);
        history.pending = calls;
        history.results.clear();
        if history.pending.is_empty() {
            history.completed = history.messages.len();
            events.emit(BrainEvent::Finished).await?;
        } else {
            for (call, update) in history.pending.iter().zip(updates) {
                events
                    .emit(
                        history
                            .scene
                            .event(ctx, &mut history.seq, call.id.clone(), update),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

impl Brain for Chat {
    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let session = client
                .transcripts
                .sessions
                .lock()
                .await
                .entry(ctx.session_id.clone())
                .or_default()
                .clone();
            let mut input = Box::pin(input.peekable());
            let mut screen = None;
            while let Some(item) = input.next().await {
                let mut history = session.lock().await;
                history.enter(ctx.generation_id)?;
                let mut turn = match item {
                    BrainInput::Observation {
                        observation,
                        scene_revision,
                    } => {
                        screen = Some((observation, scene_revision));
                        continue;
                    }
                    BrainInput::Text(text) => {
                        if !history.pending.is_empty() {
                            return Err(ModelError::Protocol("Missing tool results".into()));
                        }
                        vec![json!({"role":"user","content":text})]
                    }
                    BrainInput::ToolResult { command_id, result } => {
                        let Some(answers) = history.tool_results(
                            &client.protocol,
                            command_id,
                            media::tool_result(result),
                        )?
                        else {
                            continue;
                        };
                        answers
                    }
                    BrainInput::Audio(_) => {
                        return Err(ModelError::Config(
                            "Transcribe audio before sending it to a chat model".into(),
                        ));
                    }
                };
                // A ready observation may follow its prompt. Prefer the last
                // preceding one and never wait on the next capture.
                if screen.is_none()
                    && let Some(Some(BrainInput::Observation { .. })) =
                        input.as_mut().peek().now_or_never()
                    && let Some(BrainInput::Observation {
                        observation,
                        scene_revision,
                    }) = input.next().await
                {
                    screen = Some((observation, scene_revision));
                }
                let mut scene = history.scene;
                let has_new_image = screen.is_some();
                if let Some((o, revision)) = screen.take() {
                    scene.observation_id = Some(o.observation_id);
                    scene.revision = revision;
                    let image = media::jpeg(o.frame, client.protocol.image_limit()).await?;
                    client.protocol.attach_image(&mut turn, image)?;
                }
                client
                    .respond(&ctx, &mut history, turn, scene, has_new_image, &events)
                    .await?;
            }
            Ok(())
        })
    }
}
