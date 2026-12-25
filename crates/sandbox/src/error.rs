//! Mapping engine errors onto [`SandboxError`].

use agents_core::sandbox::SandboxError;
use bollard::errors::Error;

/// Classify a bollard error: transport failures mean the engine is
/// unreachable ([`SandboxError::Unavailable`]); a missing image too.
pub(crate) fn map_err(context: &str, err: Error) -> SandboxError {
    match err {
        Error::DockerResponseServerError {
            status_code: 404,
            ref message,
        } if message.contains("No such image") => SandboxError::Unavailable(format!(
            "runtime image missing ({message}); build or pull it before running agents"
        )),
        Error::IOError { .. }
        | Error::HyperLegacyError { .. }
        | Error::SocketNotFoundError(_)
        | Error::RequestTimeoutError
        | Error::HttpClientError { .. } => SandboxError::Unavailable(format!(
            "cannot reach the container engine ({context}): {err}"
        )),
        err => SandboxError::Other(format!("{context}: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_image_is_unavailable() {
        let err = Error::DockerResponseServerError {
            status_code: 404,
            message: "No such image: nope:1".into(),
        };
        let SandboxError::Unavailable(msg) = map_err("create container", err) else {
            panic!("expected Unavailable");
        };
        assert!(msg.contains("runtime image missing"), "{msg}");
    }

    #[test]
    fn transport_errors_are_unavailable() {
        let err = Error::SocketNotFoundError("/var/run/docker.sock".into());
        assert!(matches!(map_err("ping", err), SandboxError::Unavailable(_)));
    }

    #[test]
    fn other_server_errors_are_other() {
        let err = Error::DockerResponseServerError {
            status_code: 409,
            message: "conflict".into(),
        };
        assert!(matches!(map_err("create", err), SandboxError::Other(_)));
    }
}
