//! Only complete function calls become control updates. No partial text or
//! provider-supplied sequence number can execute a desktop action.
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{BrainEvent, Ctx, ModelError};
use crate::{
    control::{Action, Envelope, Update},
    desktop::{MouseButton, NormPoint, Rect},
    models::Target,
};

pub(super) fn declarations() -> Vec<Value> {
    let coordinate = json!({"type":"number", "minimum":0, "maximum":1});
    let point = json!({
        "type":"object",
        "description":"Fraction of the screen from top left (0,0) to bottom right (1,1). Use [0,1] on each axis, never pixels or [0,1000].",
        "properties":{"x":coordinate,"y":coordinate},"required":["x","y"]
    });
    let string = json!({"type":"string"});
    let target = json!({
        "type":"object",
        "description":r#"Choose exactly one. Prefer {"point":{"x":0.75,"y":0.2}} for visible controls. Use {"query":"button label"} only with a grounding model."#,
        "properties":{"query":string,"point":point}
    });
    let signed = json!({"type":"integer","minimum":i32::MIN,"maximum":i32::MAX});
    let size = json!({"type":"integer","minimum":1,"maximum":u32::MAX});
    let rect = json!({
        "type":"object",
        "properties":{
            "x":signed, "y":signed, "width":size, "height":size
        },
        "required":["x","y","width","height"]
    });
    let function = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","properties":properties,"required":required
        }})
    };
    vec![
        function(
            "move",
            "Move the pointer",
            json!({"target":target}),
            &["target"],
        ),
        function(
            "click",
            "Click a target. Defaults to one left click.",
            json!({"target":target,
            "button":{"type":"string","enum":["left","middle","right"]},"count":{"type":"integer","minimum":1,"maximum":u8::MAX}}),
            &["target"],
        ),
        function(
            "drag",
            "Drag between targets",
            json!({"from":target,"to":target}),
            &["from", "to"],
        ),
        function(
            "scroll",
            "Scroll at a target",
            json!({"target":target,"delta":signed}),
            &["target", "delta"],
        ),
        function(
            "key",
            r#"Press a key chord. Supply separate key names, e.g. ["Ctrl","L"]."#,
            json!({"chord":{"type":"array","items":string}}),
            &["chord"],
        ),
        function("text", "Type text", json!({"text":string}), &["text"]),
        function(
            "inspect",
            "Inspect the screen or target",
            json!({"target":target}),
            &[],
        ),
        function(
            "wait",
            "Wait for a whole number of milliseconds",
            json!({"ms":{"type":"integer","minimum":0}}),
            &["ms"],
        ),
        function("stop", "Stop the task", json!({}), &[]),
        function(
            "circle",
            "Circle a normalized point",
            json!({"center":point,"radius_px":{"type":"number","description":"Radius in pixels, greater than zero."}}),
            &["center", "radius_px"],
        ),
        function(
            "box",
            "Outline a rectangle in desktop pixels",
            json!({"bounds":rect}),
            &["bounds"],
        ),
        function(
            "arrow",
            "Draw an arrow between normalized points",
            json!({"from":point,"to":point}),
            &["from", "to"],
        ),
        function(
            "label",
            "Label a normalized point",
            json!({"at":point,"text":string}),
            &["at", "text"],
        ),
        function("clear", "Clear the annotations", json!({}), &[]),
        function(
            "semantic_action",
            "Request a native action such as focus_window, launch_app, open_url or clipboard_paste. Use click or key to minimize or close a window.",
            json!({
                "intent":string,
                "target":{"type":"string","description":"Plain text such as a window title, application name, URL or paste content."},
                "expected_effect":{"type":"string","description":"Describe the expected change for verification."}
            }),
            &["intent", "target", "expected_effect"],
        ),
    ]
}

// Only declared field names and numbers in numeric fields are safe to show.
// The schema also bounds recursion and output size regardless of the payload.
fn sanitized(args: &Value, schema: &Value) -> Value {
    match args {
        Value::Object(fields) => {
            let mut summary = serde_json::Map::new();
            if let Some(properties) = schema["properties"].as_object() {
                for (key, property) in properties {
                    if let Some(value) = fields.get(key) {
                        summary.insert(key.clone(), sanitized(value, property));
                    }
                }
            }
            if fields.len() > summary.len() {
                summary.insert("extra_fields".into(), json!(fields.len() - summary.len()));
            }
            Value::Object(summary)
        }
        Value::Number(_) if matches!(schema["type"].as_str(), Some("number" | "integer")) => {
            args.clone()
        }
        Value::Number(_) => json!("<number>"),
        Value::String(_) => json!("<string>"),
        Value::Array(items) => json!({"items":items.len()}),
        Value::Bool(_) | Value::Null => args.clone(),
    }
}

pub(super) fn warn_rejected(name: &str, args: &Value, error: &ModelError) {
    let tool = declarations()
        .into_iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_default();
    tracing::warn!(
        tool = tool["name"].as_str().unwrap_or("<unknown>"),
        reason = %error,
        args = %sanitized(args, &tool["parameters"]),
        "Rejected desktop tool call"
    );
}

pub(super) fn update(name: &str, args: Value) -> Result<Update, ModelError> {
    parse(name, &args)
        .and_then(validated)
        .inspect_err(|error| warn_rejected(name, &args, error))
}

fn invalid(message: impl Into<String>) -> ModelError {
    ModelError::Protocol(message.into())
}

// Live can encode an integer as 1.0. Never round fractional values or
// saturate a conversion. Keep native JSON integers at their full precision.
fn integer<T: TryFrom<i128>>(value: &Value, expected: &str) -> Result<T, ModelError> {
    value
        .as_number()
        .and_then(|n| {
            n.as_i128().or_else(|| {
                let f = n.as_f64()?;
                (f.fract() == 0.0 && f.abs() < (1u64 << 53) as f64).then_some(f as i128)
            })
        })
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| invalid(expected))
}

fn point(value: &Value, field: &str) -> Result<NormPoint, ModelError> {
    let axis = |key: &str| {
        value[key]
            .as_f64()
            .ok_or_else(|| invalid(format!("{field}.{key} must be a number in [0,1]")))
    };
    Ok(NormPoint {
        x: axis("x")?,
        y: axis("y")?,
    })
}

fn target(value: &Value, field: &str) -> Result<Target, ModelError> {
    if let Some(query) = value.as_str() {
        return Ok(Target::Query(query.into()));
    }
    if let Some(fields) = value.as_object().filter(|fields| fields.len() == 1) {
        if let Some(query) = fields.get("query").and_then(Value::as_str) {
            return Ok(Target::Query(query.into()));
        }
        if let Some(p) = fields.get("point") {
            return point(p, &format!("{field}.point")).map(Target::Point);
        }
    }
    Err(invalid(format!(
        r#"{field} must contain exactly one of {{"query":"label"}} or {{"point":{{"x":0.5,"y":0.5}}}} with coordinates in [0,1]"#
    )))
}

fn parse(name: &str, args: &Value) -> Result<Update, ModelError> {
    if !args.is_object() {
        return Err(invalid("Tool arguments must be a JSON object"));
    }
    let string = |key: &str| {
        args[key]
            .as_str()
            .map(String::from)
            .ok_or_else(|| invalid(format!("{key} must be a string")))
    };
    let action = match name {
        "semantic_action" => {
            return Ok(Update::SemanticAction {
                intent: string("intent")?,
                target: string("target")?,
                expected_effect: string("expected_effect")?,
            });
        }
        "text" => Action::Text(string("text")?),
        "wait" => Action::Wait(Duration::from_millis(integer(
            &args["ms"],
            "ms must be a nonnegative integer in milliseconds",
        )?)),
        "stop" => Action::Stop,
        "clear" => Action::Clear,
        "move" => Action::Move {
            target: target(&args["target"], "target")?,
        },
        "click" => Action::Click {
            target: target(&args["target"], "target")?,
            button: match args.get("button") {
                None | Some(Value::Null) => MouseButton::Left,
                Some(value) => match value.as_str() {
                    Some("left") => MouseButton::Left,
                    Some("middle") => MouseButton::Middle,
                    Some("right") => MouseButton::Right,
                    _ => return Err(invalid("button must be left, middle or right")),
                },
            },
            count: match args.get("count") {
                None | Some(Value::Null) => 1,
                Some(n) => integer(n, "count must be an integer in [1,255]")?,
            },
        },
        "drag" => Action::Drag {
            from: target(&args["from"], "from")?,
            to: target(&args["to"], "to")?,
        },
        "scroll" => Action::Scroll {
            target: target(&args["target"], "target")?,
            delta: integer(&args["delta"], "delta must be a signed 32-bit integer")?,
        },
        "key" => Action::Key {
            chord: Vec::<String>::deserialize(&args["chord"]).map_err(|_| {
                invalid(r#"chord must be an array of key names, e.g. ["Ctrl","L"]"#)
            })?,
        },
        "inspect" => Action::Inspect {
            target: args
                .get("target")
                .filter(|v| !v.is_null())
                .map(|v| target(v, "target"))
                .transpose()?,
        },
        "circle" => Action::Circle {
            center: point(&args["center"], "center")?,
            radius_px: args["radius_px"]
                .as_f64()
                .ok_or_else(|| invalid("radius_px must be a positive number in pixels"))?,
        },
        "box" => {
            let rect = &args["bounds"];
            Action::Box {
                bounds: Rect {
                    x: integer(
                        &rect["x"],
                        "bounds.x must be a signed 32-bit pixel coordinate",
                    )?,
                    y: integer(
                        &rect["y"],
                        "bounds.y must be a signed 32-bit pixel coordinate",
                    )?,
                    width: integer(
                        &rect["width"],
                        "bounds.width must be a positive 32-bit integer in pixels",
                    )?,
                    height: integer(
                        &rect["height"],
                        "bounds.height must be a positive 32-bit integer in pixels",
                    )?,
                },
            }
        }
        "arrow" => Action::Arrow {
            from: point(&args["from"], "from")?,
            to: point(&args["to"], "to")?,
        },
        "label" => Action::Label {
            at: point(&args["at"], "at")?,
            text: string("text")?,
        },
        _ => {
            return Err(invalid(
                "Unknown desktop tool. Use a declared function name.",
            ));
        }
    };
    Ok(Update::Ready(action))
}

pub fn valid_point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

fn check_point(field: &str, p: NormPoint) -> Result<(), ModelError> {
    if valid_point(p) {
        return Ok(());
    }
    let axis = if (0.0..=1.0).contains(&p.x) { "y" } else { "x" };
    Err(invalid(format!(
        "{field}.{axis} must be in [0,1]. Express x and y as fractions of screen width and height."
    )))
}

fn check_target(field: &str, target: &Target) -> Result<(), ModelError> {
    match target {
        Target::Point(p) => check_point(&format!("{field}.point"), *p),
        Target::Query(query) if query.trim().is_empty() => {
            Err(invalid(format!("{field}.query must be a nonblank string")))
        }
        Target::Query(_) => Ok(()),
    }
}

/// Also check typed updates arriving from the aggregate adapter.
pub fn validated(update: Update) -> Result<Update, ModelError> {
    // Only the aggregate gateway supplies typed cancellations here. Preserve
    // the distinction from the locally generated Live tool withdrawal even
    // when the gateway happens to send the same reason.
    if let Update::Cancelled(reason) = &update
        && reason == Update::LIVE_TOOL_CANCELLED
    {
        return Ok(Update::Cancelled(format!("Gateway: {reason}")));
    }
    if let Update::SemanticAction {
        intent,
        target,
        expected_effect,
    } = &update
    {
        if intent.trim().is_empty() {
            return Err(invalid("intent must be a nonblank string"));
        }
        if target.trim().is_empty() && !intent.eq_ignore_ascii_case("clipboard_paste") {
            return Err(invalid("target must be a nonblank string"));
        }
        if expected_effect.trim().is_empty() {
            return Err(invalid("expected_effect must describe the expected change"));
        }
    }
    let Update::Ready(action) = &update else {
        return Ok(update);
    };
    match action {
        Action::Click { count: 0, .. } => {
            return Err(invalid("count must be an integer in [1,255]"));
        }
        Action::Click { target, .. }
        | Action::Move { target }
        | Action::Scroll { target, .. }
        | Action::Inspect {
            target: Some(target),
        } => check_target("target", target)?,
        Action::Drag { from, to } => {
            check_target("from", from)?;
            check_target("to", to)?;
        }
        Action::Key { chord } => {
            if chord.is_empty() || chord.iter().any(|k| k.trim().is_empty()) {
                return Err(invalid(
                    "chord must be a nonempty array of nonblank key names",
                ));
            }
        }
        Action::Circle { center, radius_px } => {
            check_point("center", *center)?;
            if !radius_px.is_finite() || *radius_px <= 0.0 {
                return Err(invalid("radius_px must be a positive number in pixels"));
            }
        }
        Action::Box { bounds } => {
            if bounds.width == 0 || bounds.height == 0 {
                return Err(invalid(
                    "bounds.width and bounds.height must be positive pixel counts",
                ));
            }
        }
        Action::Arrow { from, to } => {
            check_point("from", *from)?;
            check_point("to", *to)?;
        }
        Action::Label { at, .. } => check_point("at", *at)?,
        Action::Inspect { target: None }
        | Action::Text(_)
        | Action::Wait(_)
        | Action::Stop
        | Action::Clear => {}
    }
    Ok(update)
}

#[derive(Default, Clone, Copy)]
pub(super) struct Scene {
    pub observation_id: Option<u64>,
    pub revision: u64,
}

impl Scene {
    pub fn event(self, ctx: &Ctx, seq: &mut u64, command_id: String, update: Update) -> BrainEvent {
        *seq += 1;
        BrainEvent::Update {
            envelope: Envelope {
                session_id: ctx.session_id.clone(),
                generation_id: ctx.generation_id,
                seq: *seq,
                command_id,
                observation_id: self.observation_id,
                scene_revision: self.revision,
            },
            update,
        }
    }
}
