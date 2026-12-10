//! ACP's client methods: files the agent asks the client to read or write, and commands it asks
//! the client to run (`fs/*`, `terminal/*`). TECH-2026-019 §4: "fs/terminal client methods
//! reject writes in `plan`".
//!
//! An agent uses them only when the client offers them at `initialize`
//! (`clientCapabilities.fs`, `clientCapabilities.terminal`), and only some adapters route their
//! work through them, so what to offer is the caller's choice ([`ClientOffer`]). The answers come
//! from a [`ClientMethods`] the caller supplies; the connection only carries the requests to it,
//! each on its own task, so a long `terminal/wait_for_exit` never stalls the agent's updates.

use agent_client_protocol::Error;
use agent_client_protocol::v1::schema::{
    ClientCapabilities, CreateTerminalRequest, CreateTerminalResponse, FileSystemCapabilities,
    KillTerminalRequest, KillTerminalResponse, ReadTextFileRequest, ReadTextFileResponse,
    ReleaseTerminalRequest, ReleaseTerminalResponse, TerminalOutputRequest, TerminalOutputResponse,
    WaitForTerminalExitRequest, WaitForTerminalExitResponse, WriteTextFileRequest,
    WriteTextFileResponse,
};
use async_trait::async_trait;

/// What the client offers the agent at `initialize`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientOffer {
    /// `fs/read_text_file` and `fs/write_text_file`.
    pub fs: bool,
    /// `terminal/*`.
    pub terminal: bool,
    /// Codex's own extension (`_meta.terminal_output`): the agent runs its commands itself but
    /// streams their output in its tool updates' `_meta`.
    pub terminal_output_meta: bool,
}

impl ClientOffer {
    /// The capabilities sent at `initialize`. File and terminal methods are offered only when there
    /// is a [`ClientMethods`] to answer them.
    pub(crate) fn capabilities(self, can_answer: bool) -> ClientCapabilities {
        let fs = self.fs && can_answer;
        let mut caps = ClientCapabilities::new()
            .fs(FileSystemCapabilities::new()
                .read_text_file(fs)
                .write_text_file(fs))
            .terminal(self.terminal && can_answer);
        if self.terminal_output_meta {
            let mut meta = serde_json::Map::new();
            meta.insert("terminal_output".to_owned(), serde_json::Value::Bool(true));
            caps = caps.meta(meta);
        }
        caps
    }
}

/// Answers the agent's file and terminal requests. Every method answers: a refusal or a failure is
/// an [`Error`] the agent sees as the request's result.
// `async_trait` marks each boxed future `#[must_use]`, which a boxed future already is.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait ClientMethods: Send + Sync {
    async fn read_text_file(&self, req: ReadTextFileRequest)
    -> Result<ReadTextFileResponse, Error>;
    async fn write_text_file(
        &self,
        req: WriteTextFileRequest,
    ) -> Result<WriteTextFileResponse, Error>;
    async fn create_terminal(
        &self,
        req: CreateTerminalRequest,
    ) -> Result<CreateTerminalResponse, Error>;
    /// [`create_terminal`](Self::create_terminal) for the agent's request `request_id` (its
    /// JSON-RPC id as it came on the wire, as JSON text). A relay can hand a client a request an
    /// earlier client was given and never answered, so a client that can start each request's
    /// command once keys the command on it. What the connection calls; by default
    /// [`create_terminal`](Self::create_terminal).
    async fn create_terminal_for(
        &self,
        req: CreateTerminalRequest,
        request_id: String,
    ) -> Result<CreateTerminalResponse, Error> {
        let _ = request_id;
        self.create_terminal(req).await
    }
    async fn terminal_output(
        &self,
        req: TerminalOutputRequest,
    ) -> Result<TerminalOutputResponse, Error>;
    async fn wait_for_terminal_exit(
        &self,
        req: WaitForTerminalExitRequest,
    ) -> Result<WaitForTerminalExitResponse, Error>;
    async fn kill_terminal(&self, req: KillTerminalRequest) -> Result<KillTerminalResponse, Error>;
    async fn release_terminal(
        &self,
        req: ReleaseTerminalRequest,
    ) -> Result<ReleaseTerminalResponse, Error>;
}

impl std::fmt::Debug for dyn ClientMethods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientMethods")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_offered_by_default() {
        let caps = serde_json::to_value(ClientOffer::default().capabilities(true)).unwrap();
        assert_eq!(caps["fs"]["readTextFile"], false);
        assert_eq!(caps["terminal"], false);
        assert!(caps.get("_meta").is_none());
    }

    #[test]
    fn files_and_terminals_are_offered_only_with_someone_to_answer() {
        let offer = ClientOffer {
            fs: true,
            terminal: true,
            terminal_output_meta: false,
        };
        let caps = serde_json::to_value(offer.capabilities(true)).unwrap();
        assert_eq!(caps["fs"]["readTextFile"], true);
        assert_eq!(caps["fs"]["writeTextFile"], true);
        assert_eq!(caps["terminal"], true);
        let caps = serde_json::to_value(offer.capabilities(false)).unwrap();
        assert_eq!(caps["fs"]["writeTextFile"], false);
        assert_eq!(caps["terminal"], false);
    }

    #[test]
    fn codex_terminal_output_rides_in_meta() {
        let offer = ClientOffer {
            terminal_output_meta: true,
            ..ClientOffer::default()
        };
        let caps = serde_json::to_value(offer.capabilities(false)).unwrap();
        assert_eq!(caps["_meta"]["terminal_output"], true);
    }
}
