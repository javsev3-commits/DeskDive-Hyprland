//! Provider clients speak the same streaming event contract to control.
mod anthropic;
mod chat;
mod deepseek;
mod echo;
pub(super) mod gemini_live;
pub(super) mod media;
mod ollama;
mod openai_compat;
mod responses;
pub(super) mod tools;
pub(super) mod transport;

use std::sync::Arc;

use super::{Brain, BrainEvent, BrainInput, Ctx, Input, ModelError, Output, ProfileConfig};

struct Disabled;

impl Brain for Disabled {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        Box::pin(futures::stream::once(async {
            Err(ModelError::Unavailable(
                "No brain selected. Choose a profile with --config.".into(),
            ))
        }))
    }
}

pub fn build(profile: &ProfileConfig, api_key: Option<&str>) -> Result<Arc<dyn Brain>, ModelError> {
    if profile.adapter == "disabled" {
        return Ok(Arc::new(Disabled));
    }
    if profile.adapter == "gemini-live" {
        return Ok(Arc::new(gemini_live::Live::new(profile, api_key)?));
    }
    if profile.adapter == "openai-responses" {
        return Ok(Arc::new(responses::Responses::new(profile, api_key)?));
    }
    Ok(Arc::new(chat::Chat::new(profile, api_key)?))
}
