//! Errors as the frontend sees them: a kind it can act on and a message to show.

use serde::Serialize;

use scrip_core::CoreError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// No scripd answers on the socket: start it (or let the app start it) and retry.
    Unreachable,
    /// The person (or a newer pairing) abandoned the request.
    Cancelled,
    /// The scratchpad changed on another device since the editor read it; nothing was saved.
    Conflict,
    /// The request reached scripd and failed; the message says why.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandError {
    pub kind: ErrorKind,
    pub message: String,
}

impl CommandError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Failed,
            message: message.into(),
        }
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Unreachable,
            message: message.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Cancelled,
            message: "cancelled".into(),
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

impl From<CoreError> for CommandError {
    fn from(e: CoreError) -> Self {
        let CoreError::Invalid(detail) = &e else {
            return Self::failed(e.to_string());
        };
        // The socket client reports these two before or instead of any reply.
        if detail.starts_with("cannot reach scripd")
            || detail == "scripd closed the connection"
            || detail.starts_with(scrip_core::service::ipc::NO_ANSWER)
        {
            return Self::unreachable(detail.clone());
        }
        if detail == "cancelled" {
            return Self::cancelled();
        }
        // The daemon's errors arrive as the text of its own error (often itself "invalid
        // input: …"); show the reason once.
        let mut message = detail.as_str();
        while let Some(rest) = message.strip_prefix("invalid input: ") {
            message = rest;
        }
        if message == scrip_core::PAD_CHANGED {
            return Self {
                kind: ErrorKind::Conflict,
                message: message.to_owned(),
            };
        }
        Self::failed(message)
    }
}

impl From<std::io::Error> for CommandError {
    fn from(e: std::io::Error) -> Self {
        CoreError::from(e).into()
    }
}

impl From<tokio::task::JoinError> for CommandError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::failed(format!("the request stopped unexpectedly: {e}"))
    }
}

pub type CommandResult<T> = std::result::Result<T, CommandError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_failures_are_unreachable_and_the_rest_failed() {
        let down = CommandError::from(CoreError::Invalid(
            "cannot reach scripd at /run/user/1000/scrip.sock (No such file); is it running?"
                .into(),
        ));
        assert_eq!(down.kind, ErrorKind::Unreachable);
        assert!(down.message.contains("is it running"));
        let gone = CommandError::from(CoreError::Invalid("scripd closed the connection".into()));
        assert_eq!(gone.kind, ErrorKind::Unreachable);
        let cancelled = CommandError::from(CoreError::Invalid("cancelled".into()));
        assert_eq!(cancelled.kind, ErrorKind::Cancelled);
        let refused = CommandError::from(CoreError::Invalid(
            "invalid input: no item matches abcd".into(),
        ));
        assert_eq!(refused.kind, ErrorKind::Failed);
        assert_eq!(refused.message, "no item matches abcd");
        let silent = CommandError::from(CoreError::Invalid(
            "scripd did not answer within 15 s".into(),
        ));
        assert_eq!(silent.kind, ErrorKind::Unreachable);
        // Locally, and as the daemon's error text over the socket.
        for changed in [
            scrip_core::PAD_CHANGED.to_owned(),
            format!("invalid input: {}", scrip_core::PAD_CHANGED),
        ] {
            assert_eq!(
                CommandError::from(CoreError::Invalid(changed)).kind,
                ErrorKind::Conflict
            );
        }
        let io = CommandError::from(CoreError::Io(std::io::Error::other("disk full")));
        assert_eq!(io.kind, ErrorKind::Failed);
        assert!(io.message.contains("disk full"));
    }

    #[test]
    fn errors_serialize_for_the_frontend() -> Result<(), serde_json::Error> {
        let json = serde_json::to_value(CommandError::unreachable("down"))?;
        assert_eq!(
            json,
            serde_json::json!({"kind": "unreachable", "message": "down"})
        );
        Ok(())
    }
}
