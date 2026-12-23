//! In-memory dialogue for one turn. Protocol replay data stays with its producer.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) enum Part {
    Text(String),
    Image { mime: String, data: String },
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) enum Message {
    System(String),
    User(Vec<Part>),
    Assistant {
        text: String,
        calls: Vec<Call>,
        replay: Option<Value>,
    },
    Tool {
        id: String,
        name: String,
        content: String,
        is_error: bool,
    },
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User(vec![Part::Text(text.into())])
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::Assistant {
            text: text.into(),
            calls: Vec::new(),
            replay: None,
        }
    }
    pub fn has_image(&self) -> bool {
        matches!(self, Self::User(parts) if parts.iter().any(|part| matches!(part, Part::Image { .. })))
    }

    pub fn text(&self) -> &str {
        match self {
            Self::System(text) | Self::Assistant { text, .. } => text,
            Self::User(parts) => match parts.as_slice() {
                [Part::Text(text)] => text,
                _ => "",
            },
            Self::Tool { content, .. } => content,
        }
    }
}
