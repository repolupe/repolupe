//! The tools of the user's MCP servers and the ones shared with them, see
//! [`crate::service::mcp`]. The model calls them as
//! `mcp__<server>__<tool>`: `<server>` is a slug of the server's name (lowercase letters,
//! digits and single `_`), `<tool>` the tool's own name, with characters the LLM APIs reject
//! replaced. Names that would be longer than 64 characters get a hash instead of their end.
//!
//! The tools come from the list stored at the last connection, so the definitions stay the
//! same during the answer. A server is connected to on its first call of the answer.
//!
//! An answer gets at most [`MAX_TOOLS`] MCP tools, with definitions of at most
//! [`MAX_DEFINITION_BYTES`] together, shared fairly by the servers (see [`select`]).
//!
//! The model sees only errors and short results of the tools: the results are stored for
//! [`super::RUN_SCRIPT`], so the model processes them with scripts instead of reading them, see
//! [`super::support::results`]. Files in a result are part of it as text: the first image is
//! also shown to the model, like [`super::READ_FILE`] shows one, and documents (PDFs) are
//! converted to Markdown, see [`crate::service::extraction`]. Other files are only described.

use super::support::results::{ResultValue, StoredResults};
use super::support::{MAX_OUTPUT_CHARS, format_size};
use super::{Call, ToolError, ToolOutput};
use crate::config::error::AppError;
use crate::config::state::DatabasePool;
use crate::model::document_extraction::DocumentExtraction;
use crate::model::mcp_server::McpTool;
use crate::service::extraction::{self, DocumentExtractor, MAX_DOCUMENT_SIZE};
use crate::service::image::{self, MAX_IMAGE_BYTES};
use crate::service::llm::{Image, ToolDefinition};
use crate::service::mcp::{
    ConnectError, McpClient, McpSession, McpTarget, hide_url, maybe_processed, service_error,
};
use crate::service::pdf;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub(crate) const PREFIX: &str = "mcp__";
/// The longest tool names the LLM APIs accept.
const MAX_NAME_LENGTH: usize = 64;
const MAX_SLUG_LENGTH: usize = 20;
const HASH_LENGTH: usize = 8;
const CALL_TIMEOUT: Duration = Duration::from_mins(2);
/// How long converting a document in a result may take, with the wait for a conversion that
/// is running. The call is not repeated, as it may have side effects, so the result is returned
/// without the text of a document that took longer.
const CONVERSION_TIMEOUT: Duration = Duration::from_mins(2);
/// OpenAI accepts at most 128 tools per request, which leaves room for the built-in ones.
const MAX_TOOLS: usize = 100;
/// Some 30k to 40k tokens, sent with every request of an answer.
pub(crate) const MAX_DEFINITION_BYTES: usize = 128 * 1024;

/// A server whose tools the model gets, with how to connect to it.
pub(crate) struct McpServerTools {
    pub(crate) target: McpTarget,
    /// The server's `updated_at` when `target` was read, see
    /// [`McpClient::require_authorization`].
    pub(crate) updated_at: DateTime<Utc>,
    pub(crate) name: String,
    /// The owner's user name if the server is shared with the user, `None` for their own.
    pub(crate) shared_by: Option<String>,
    pub(crate) tools: Vec<McpTool>,
}

/// The MCP tools of an answer.
#[derive(Default)]
pub(super) struct McpTools {
    client: Option<Arc<McpClient>>,
    /// Converts the documents in results.
    extractor: Option<Arc<DocumentExtractor>>,
    servers: Vec<Server>,
    /// The name the model calls a tool by, to its server and tool.
    names: BTreeMap<String, (usize, usize)>,
}

struct Server {
    target: McpTarget,
    updated_at: DateTime<Utc>,
    name: String,
    shared_by: Option<String>,
    /// With the names the model calls them by.
    tools: Vec<(String, McpTool)>,
    /// Opened by the first call.
    session: Mutex<Option<Arc<McpSession>>>,
}

pub(super) struct Args {
    server: usize,
    tool: usize,
    arguments: Map<String, Value>,
}

impl McpTools {
    pub(super) fn new(
        client: Arc<McpClient>,
        extractor: Arc<DocumentExtractor>,
        servers: Vec<McpServerTools>,
    ) -> Self {
        Self::build(Some(client), Some(extractor), servers)
    }

    /// Without a client for tests, which then can't connect.
    fn build(
        client: Option<Arc<McpClient>>,
        extractor: Option<Arc<DocumentExtractor>>,
        mut servers: Vec<McpServerTools>,
    ) -> Self {
        select(&mut servers);
        let mut slugs = BTreeSet::new();
        let mut names = BTreeMap::new();
        let servers = servers
            .into_iter()
            .enumerate()
            .map(|(index, server)| {
                let base = slug(&server.name);
                let mut slug = base.clone();
                let mut n = 2;
                while !slugs.insert(slug.clone()) {
                    slug = format!("{base}_{n}");
                    n += 1;
                }
                let tools = server
                    .tools
                    .into_iter()
                    .enumerate()
                    .map(|(tool_index, tool)| {
                        let base = tool_name(&slug, &tool.name);
                        let mut name = base.clone();
                        let mut n = 2;
                        while names.contains_key(&name) {
                            name = tool_name(&slug, &format!("{}_{n}", tool.name));
                            n += 1;
                        }
                        names.insert(name.clone(), (index, tool_index));
                        (name, tool)
                    })
                    .collect();
                Server {
                    target: server.target,
                    updated_at: server.updated_at,
                    name: server.name,
                    shared_by: server.shared_by,
                    tools,
                    session: Mutex::new(None),
                }
            })
            .collect();
        Self {
            client,
            extractor,
            servers,
            names,
        }
    }

    /// Whether the model gets any MCP tools.
    pub(super) fn has_tools(&self) -> bool {
        !self.names.is_empty()
    }

    /// The names of the servers whose tools the model gets, with the owner's user name for the
    /// ones shared with the user.
    pub(super) fn server_names(&self) -> Vec<(&str, Option<&str>)> {
        self.servers
            .iter()
            .filter(|s| !s.tools.is_empty())
            .map(|s| (s.name.as_str(), s.shared_by.as_deref()))
            .collect()
    }

    pub(super) fn definitions(&self) -> impl Iterator<Item = ToolDefinition> + '_ {
        self.servers.iter().flat_map(|server| {
            server.tools.iter().map(|(name, tool)| {
                // The system prompt names the servers, and each result says where it is stored.
                let about = tool.description.as_deref().or(tool.title.as_deref());
                ToolDefinition {
                    name: name.clone(),
                    description: match about.map(str::trim) {
                        Some(about) if !about.is_empty() => about.to_string(),
                        _ => format!("A tool of the MCP server \"{}\".", server.name),
                    },
                    input_schema: Value::Object(tool.input_schema.clone()),
                }
            })
        })
    }

    /// `None` if there is no MCP tool named `name`.
    pub(super) fn parse(&self, name: &str, input: &Value) -> Option<Result<Call, String>> {
        let &(server, tool) = self.names.get(name)?;
        Some(match input {
            Value::Object(arguments) => Ok(Call::Mcp(Args {
                server,
                tool,
                arguments: arguments.clone(),
            })),
            Value::Null => Ok(Call::Mcp(Args {
                server,
                tool,
                arguments: Map::new(),
            })),
            _ => Err(format!("The arguments of {name} must be a JSON object.")),
        })
    }

    /// Stores the result in `results`, the model only gets errors and short results.
    pub(super) async fn run(
        &self,
        args: &Args,
        db: &DatabasePool,
        results: &StoredResults,
    ) -> Result<ToolOutput, ToolError> {
        let server = &self.servers[args.server];
        let (_, tool) = &server.tools[args.tool];
        let session = self.session(server).await?;
        let params =
            CallToolRequestParams::new(tool.name.clone()).with_arguments(args.arguments.clone());
        let result = match tokio::time::timeout(CALL_TIMEOUT, session.call_tool(params)).await {
            Ok(Ok(result)) => result,
            Ok(Err(e)) if maybe_processed(&e) => {
                tracing::info!(
                    "Lost the connection to MCP server {} during a tool call: {e}",
                    server.target.id
                );
                return Err(ToolError::Invalid(format!(
                    "The connection to the MCP server \"{}\" was lost during the call. The \
                    tool may or may not have run, so check that before calling it again.",
                    server.name
                )));
            }
            Ok(Err(e)) => {
                return Err(self
                    .failure(server, service_error(&e, server.target.id))
                    .await);
            }
            Err(_) => {
                return Err(ToolError::Invalid(format!(
                    "The MCP server \"{}\" did not respond within {} minutes.",
                    server.name,
                    CALL_TIMEOUT.as_secs() / 60
                )));
            }
        };
        if result.is_error == Some(true) {
            return Err(ToolError::Invalid(error_text(result)));
        }
        let received = self.receive(server, db, result).await?;
        let content = match received.value {
            Some(value) => results.store(value)?,
            None => "The tool returned nothing.".to_string(),
        };
        Ok(ToolOutput {
            image: received.image,
            ..ToolOutput::text(content)
        })
    }

    /// What the tool returned: its structured content, or else its content as text, parsed if
    /// it is a JSON object or array, as tools often return JSON as text. The first image in the
    /// content is shown to the model, and documents are converted to Markdown unless the
    /// structured content replaces the text.
    async fn receive(
        &self,
        server: &Server,
        db: &DatabasePool,
        result: CallToolResult,
    ) -> Result<Received, ToolError> {
        let structured = result.structured_content;
        let mut image = None;
        let mut texts = Vec::new();
        for block in result.content {
            let text = match block {
                ContentBlock::Image(block) => {
                    let file = File {
                        label: "Image".to_string(),
                        mime_type: Some(block.mime_type),
                        data: block.data,
                    };
                    self.read_file(server, db, file, &mut image, false).await?
                }
                ContentBlock::Resource(resource) => match resource.resource {
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => {
                        let file = File {
                            label: format!("Resource {uri}"),
                            mime_type,
                            data: blob,
                        };
                        let convert = structured.is_none();
                        self.read_file(server, db, file, &mut image, convert)
                            .await?
                    }
                    resource => describe(ContentBlock::resource(resource)),
                },
                block => describe(block),
            };
            texts.push(text);
        }
        let value = match structured {
            Some(structured) => Some(ResultValue::Json(structured)),
            None => text_value(texts.join("\n\n")),
        };
        Ok(Received { value, image })
    }

    /// The text for `file`, a file in a result. An image is put into `image` if there is none
    /// yet, a document converted to Markdown if `convert` (its extraction stored in `db`).
    async fn read_file(
        &self,
        server: &Server,
        db: &DatabasePool,
        file: File,
        image: &mut Option<Image>,
        convert: bool,
    ) -> Result<String, ToolError> {
        let File {
            label,
            mime_type,
            data,
        } = file;
        let declared = mime_type.as_deref().unwrap_or("binary");
        // About the size decoded
        let size = (data.len() / 4 * 3) as u64;
        if size > MAX_DOCUMENT_SIZE {
            return Ok(format!(
                "[{label} ({declared}, {}) not shown, it is too large]",
                format_size(size)
            ));
        }
        let Ok(content) = BASE64.decode(data.trim()) else {
            return Ok(format!(
                "[{label} ({declared}) not shown, it is not valid base64]"
            ));
        };
        let size = content.len() as u64;
        match file_kind(mime_type.as_deref(), &content) {
            Some(FileKind::Image) if image.is_some() => Ok(format!(
                "[{label} ({declared}) not shown, only the first image of a result is]"
            )),
            Some(FileKind::Image) if size > MAX_IMAGE_BYTES => Ok(format!(
                "[{label} ({declared}, {}) not shown, it is too large]",
                format_size(size)
            )),
            Some(FileKind::Image) => {
                // Decoding and scaling a photo takes a while
                let prepared = tokio::task::spawn_blocking(move || image::prepare(&content))
                    .await
                    .map_err(|e| {
                        AppError::InternalServerError(format!("Preparing an image failed: {e}"))
                    })?;
                Ok(match prepared {
                    Ok(prepared) => {
                        *image = Some(prepared.image);
                        format!("[{label}: {}, shown to you]", prepared.description)
                    }
                    Err(e) => format!("[{label} can't be shown. {e}.]"),
                })
            }
            Some(FileKind::Document(mime_type)) if convert => {
                let extractor = self.extractor.as_ref().ok_or_else(|| {
                    AppError::InternalServerError("MCP tools without the extractor".to_string())
                })?;
                let log_label = format!("a document of MCP server {}", server.target.id);
                let extraction = extractor
                    .convert_now(db, &log_label, content, mime_type, CONVERSION_TIMEOUT)
                    .await;
                Ok(match extraction {
                    DocumentExtraction::Completed { markdown, ocr } => {
                        let ocr = if ocr {
                            ", its scanned pages recognized with OCR, so the text may contain \
                            errors"
                        } else {
                            ""
                        };
                        format!("[{label} ({mime_type}), as Markdown{ocr}]\n\n{markdown}")
                    }
                    DocumentExtraction::Failed { error } => {
                        format!("[{label} could not be converted to text. {error}.]")
                    }
                })
            }
            _ => Ok(format!("[{label} ({declared}) not shown]")),
        }
    }

    /// The session with the server, connecting on the first call. Calls running at the same
    /// time share it.
    async fn session(&self, server: &Server) -> Result<Arc<McpSession>, ToolError> {
        let mut session = server.session.lock().await;
        if let Some(session) = session.as_ref() {
            return Ok(session.clone());
        }
        let client = self.client.as_ref().ok_or_else(|| {
            ToolError::Internal(crate::config::error::AppError::InternalServerError(
                "MCP tools without a client".to_string(),
            ))
        })?;
        match client.connect(&server.target).await {
            Ok(connected) => Ok(session.insert(Arc::new(connected)).clone()),
            Err(e) => Err(self.failure(server, e).await),
        }
    }

    /// The result for the model when the server failed. A server that wants a new sign-in is
    /// marked as such, so its tools are not offered until the user signed in again. One that
    /// refused the request (HTTP 403) fails only this call: the credentials may lack a
    /// permission for it, but are still valid. For servers shared with the user, the reasons
    /// leave out the server's URL but its origin, which may contain the owner's key.
    async fn failure(&self, server: &Server, error: ConnectError) -> ToolError {
        match error {
            ConnectError::AuthorizationRequired { .. } => {
                if let Some(client) = &self.client {
                    client
                        .require_authorization(server.target.id, server.updated_at)
                        .await;
                }
                let who = match &server.shared_by {
                    Some(owner) => format!("Its owner, {owner}, who shared it with the user,"),
                    None => "The user".to_string(),
                };
                ToolError::Invalid(format!(
                    "The MCP server \"{}\" rejected the credentials. {who} has to sign in to it \
                    again (or set a new token) in the settings.",
                    server.name
                ))
            }
            ConnectError::Forbidden { .. } => {
                let reason = if error.insufficient_scope() {
                    "It needs a permission (OAuth scope) the user did not grant."
                } else {
                    "The credentials may lack a permission for it."
                };
                ToolError::Invalid(format!(
                    "The MCP server \"{}\" refused the request (HTTP 403 Forbidden). {reason}",
                    server.name
                ))
            }
            ConnectError::Failed(message) => {
                // May contain its URL, e.g. in the errors of requests.
                let message = match server.shared_by {
                    Some(_) => hide_url(&message, &server.target.url),
                    None => message,
                };
                ToolError::Invalid(format!(
                    "The MCP server \"{}\" failed: {message}",
                    server.name
                ))
            }
        }
    }
}

#[cfg(test)]
impl McpTools {
    /// The tools `tools` of a server named `name`, without a client, so calls fail.
    pub(super) fn unconnected(name: &str, tools: &[&str]) -> Self {
        Self::build(None, None, vec![tests::server(name, tools)])
    }
}

/// Leaves out the tools beyond [`MAX_TOOLS`] and [`MAX_DEFINITION_BYTES`]. The servers take
/// turns, one tool each in their order, so each gets a fair share. A tool too large for the
/// bytes left is skipped, the following ones may still fit.
fn select(servers: &mut [McpServerTools]) {
    let mut keep: Vec<Vec<bool>> = servers
        .iter()
        .map(|server| vec![false; server.tools.len()])
        .collect();
    let rounds = servers.iter().map(|s| s.tools.len()).max().unwrap_or(0);
    let mut count = 0;
    let mut bytes = 0;
    'rounds: for round in 0..rounds {
        for (server, keep) in servers.iter().zip(&mut keep) {
            let Some(tool) = server.tools.get(round) else {
                continue;
            };
            if count == MAX_TOOLS {
                break 'rounds;
            }
            let size = tool.definition_bytes;
            if bytes + size <= MAX_DEFINITION_BYTES {
                keep[round] = true;
                count += 1;
                bytes += size;
            }
        }
    }
    for (server, keep) in servers.iter_mut().zip(keep) {
        let total = server.tools.len();
        let mut keep = keep.into_iter();
        server.tools.retain(|_| keep.next().unwrap_or(false));
        if server.tools.len() < total {
            tracing::info!(
                "Offering {} of the {total} tools of MCP server {}, too many tools altogether",
                server.tools.len(),
                server.target.id
            );
        }
    }
}

/// About the size of the tool's definition as sent to the LLM, with `schema_bytes` the size of
/// its schema as JSON. Stored with the tool as [`McpTool::definition_bytes`].
pub(crate) fn definition_bytes(tool: &McpTool, schema_bytes: usize) -> usize {
    let about = tool.description.as_ref().or(tool.title.as_ref());
    schema_bytes.saturating_add(tool.name.len() + about.map_or(0, String::len))
}

/// What a successful call returned, see [`McpTools::receive`].
struct Received {
    /// `None` if the tool returned nothing.
    value: Option<ResultValue>,
    image: Option<Image>,
}

/// An image or an embedded resource with binary content in a result.
struct File {
    /// What the model calls it, e.g. `Resource <uri>`.
    label: String,
    mime_type: Option<String>,
    /// Base64.
    data: String,
}

enum FileKind {
    /// One [`image::prepare`] takes.
    Image,
    /// One that is converted to Markdown, of this MIME type.
    Document(&'static str),
}

/// What `content`, a file declared as `mime_type`, is: by its signature first, since servers
/// often declare a generic type (`application/octet-stream`) or another image type, else by
/// `mime_type`, without its parameters and in any case, e.g. for a PDF with bytes before its
/// header.
fn file_kind(mime_type: Option<&str>, content: &[u8]) -> Option<FileKind> {
    if image::mime_type(content).is_some() {
        return Some(FileKind::Image);
    }
    if content.starts_with(b"%PDF-") {
        return Some(FileKind::Document(pdf::MIME_TYPE));
    }
    let essence = mime_type?.split(';').next()?.trim().to_ascii_lowercase();
    extraction::document_type(&essence).map(FileKind::Document)
}

/// The text of a result, parsed if it is a JSON object or array, as tools often return JSON as
/// text. `None` if it is empty.
fn text_value(text: String) -> Option<ResultValue> {
    if text.is_empty() {
        return None;
    }
    if text.trim_start().starts_with(['{', '['])
        && let Ok(value) = serde_json::from_str(&text)
    {
        return Some(ResultValue::Json(value));
    }
    Some(ResultValue::Text(text))
}

/// What a failed call returned, cut at [`MAX_OUTPUT_CHARS`].
fn error_text(result: CallToolResult) -> String {
    let mut text = content_text(result.content);
    if text.is_empty()
        && let Some(structured) = result.structured_content
    {
        text = serde_json::to_string_pretty(&structured).unwrap_or_default();
    }
    if text.is_empty() {
        return "The tool failed without saying why.".to_string();
    }
    match text.char_indices().nth(MAX_OUTPUT_CHARS) {
        Some((end, _)) => format!(
            "{}\n\n[The result was cut at {MAX_OUTPUT_CHARS} characters.]",
            &text[..end]
        ),
        None => text,
    }
}

/// The content as text, with images and other files only described.
fn content_text(content: Vec<ContentBlock>) -> String {
    content
        .into_iter()
        .map(describe)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The block as text, images and other files only described.
fn describe(block: ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text,
        ContentBlock::Image(image) => format!("[An image ({}) not shown]", image.mime_type),
        ContentBlock::Audio(audio) => format!("[Audio ({}) not shown]", audio.mime_type),
        ContentBlock::Resource(resource) => match resource.resource {
            ResourceContents::TextResourceContents { uri, text, .. } => {
                format!("[Resource {uri}]\n{text}")
            }
            ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
                "[Resource {uri} ({}) not shown]",
                mime_type.as_deref().unwrap_or("binary")
            ),
            _ => "[A resource of an unknown kind not shown]".to_string(),
        },
        ContentBlock::ResourceLink(link) => format!("[Resource {}: {}]", link.name, link.uri),
        _ => "[Content of an unknown kind not shown]".to_string(),
    }
}

/// Lowercase ASCII letters and digits, separated by single `_`.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let mut slug: String = slug.chars().take(MAX_SLUG_LENGTH).collect();
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        "server".to_string()
    } else {
        slug
    }
}

/// `mcp__<slug>__<tool>`, with the characters of `tool` the LLM APIs reject replaced, and a
/// hash of `tool` instead of its end if it would be too long.
fn tool_name(slug: &str, tool: &str) -> String {
    let prefix = format!("{PREFIX}{slug}__");
    let sanitized: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if prefix.len() + sanitized.len() <= MAX_NAME_LENGTH {
        return format!("{prefix}{sanitized}");
    }
    let hash = hex::encode(Sha256::digest(tool.as_bytes()));
    let keep = MAX_NAME_LENGTH - prefix.len() - HASH_LENGTH - 1;
    format!("{prefix}{}_{}", &sanitized[..keep], &hash[..HASH_LENGTH])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::remote_access::RemoteAccess;
    use crate::service::mcp::Credentials;
    use serde_json::json;
    use uuid::Uuid;

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.to_string(),
            title: None,
            description: Some("Does things.".to_string()),
            input_schema: json!({"type": "object"}).as_object().unwrap().clone(),
            definition_bytes: 100,
        }
    }

    pub(super) fn server(name: &str, tools: &[&str]) -> McpServerTools {
        McpServerTools {
            target: McpTarget {
                id: Uuid::now_v7(),
                url: "https://mcp.example.com/mcp".to_string(),
                access: RemoteAccess::Public,
                credentials: Credentials::None,
            },
            updated_at: Utc::now(),
            name: name.to_string(),
            shared_by: None,
            tools: tools.iter().map(|t| tool(t)).collect(),
        }
    }

    fn tools(servers: Vec<McpServerTools>) -> McpTools {
        McpTools::build(None, None, servers)
    }

    #[test]
    fn slugs_names() {
        assert_eq!(slug("Linear"), "linear");
        assert_eq!(slug("My  Server (prod)"), "my_server_prod");
        assert_eq!(slug("--Ünïcode--"), "n_code");
        assert_eq!(slug("日本"), "server");
        assert_eq!(
            slug("a very long server name indeed"),
            "a_very_long_server_n"
        );
        assert_eq!(slug("abcdefghijklmnopqrs_t"), "abcdefghijklmnopqrs");
    }

    #[test]
    fn names_tools() {
        assert_eq!(
            tool_name("linear", "list_issues"),
            "mcp__linear__list_issues"
        );
        assert_eq!(tool_name("x", "get.user/info"), "mcp__x__get_user_info");
        let long = "a".repeat(80);
        let name = tool_name("linear", &long);
        assert_eq!(name.len(), MAX_NAME_LENGTH);
        assert!(name.starts_with("mcp__linear__aaaa"));
        assert_ne!(name, tool_name("linear", &format!("{long}b")));
    }

    #[test]
    fn keeps_names_unique() {
        let mut wiki = server("Wiki", &["a.b", "a_b"]);
        wiki.shared_by = Some("alice".to_string());
        let tools = tools(vec![
            server("Docs", &["search", "search"]),
            server("docs", &["search"]),
            wiki,
        ]);
        let names: Vec<String> = tools.definitions().map(|d| d.name).collect();
        assert_eq!(
            names,
            [
                "mcp__docs__search",
                "mcp__docs__search_2",
                "mcp__docs_2__search",
                "mcp__wiki__a_b",
                "mcp__wiki__a_b_2",
            ]
        );
        assert_eq!(
            tools.server_names(),
            [("Docs", None), ("docs", None), ("Wiki", Some("alice"))]
        );
        let descriptions: Vec<String> = tools.definitions().map(|d| d.description).collect();
        assert_eq!(descriptions[0], "Does things.");
    }

    #[test]
    fn describes_tools_without_a_description() {
        let mut docs = server("Docs", &["find", "search"]);
        docs.tools[0].description = None;
        let tools = tools(vec![docs]);
        let descriptions: Vec<String> = tools.definitions().map(|d| d.description).collect();
        assert_eq!(
            descriptions,
            ["A tool of the MCP server \"Docs\".", "Does things."]
        );
    }

    #[test]
    fn shares_the_tools_among_servers() {
        let names =
            |prefix: &str| -> Vec<String> { (0..70).map(|n| format!("{prefix}{n}")).collect() };
        let (a, b) = (names("a"), names("b"));
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        let b: Vec<&str> = b.iter().map(String::as_str).collect();
        let tools = tools(vec![server("A", &a), server("B", &b)]);
        let names: Vec<String> = tools.definitions().map(|d| d.name).collect();
        assert_eq!(names.len(), MAX_TOOLS);
        assert_eq!(names[0], "mcp__a__a0");
        assert_eq!(names[49], "mcp__a__a49");
        assert_eq!(names[50], "mcp__b__b0");
    }

    #[test]
    fn skips_tools_beyond_the_bytes() {
        let mut large = server("A", &["large", "small"]);
        large.tools[0].definition_bytes = 100 * 1024;
        let mut other = server("B", &["large"]);
        other.tools[0].definition_bytes = 100 * 1024;
        let tools = tools(vec![large, other]);
        let names: Vec<String> = tools.definitions().map(|d| d.name).collect();
        assert_eq!(names, ["mcp__a__large", "mcp__a__small"]);
        assert_eq!(tools.server_names(), [("A", None)]);
    }

    #[test]
    fn parses_calls() {
        let tools = tools(vec![server("Docs", &["search"])]);
        assert!(tools.parse("mcp__docs__other", &json!({})).is_none());
        assert!(matches!(
            tools.parse("mcp__docs__search", &json!({"q": "x"})),
            Some(Ok(Call::Mcp(Args {
                server: 0,
                tool: 0,
                ..
            })))
        ));
        assert!(matches!(
            tools.parse("mcp__docs__search", &Value::Null),
            Some(Ok(Call::Mcp(_)))
        ));
        assert_eq!(
            tools
                .parse("mcp__docs__search", &json!([1]))
                .unwrap()
                .err()
                .unwrap(),
            "The arguments of mcp__docs__search must be a JSON object."
        );
    }

    /// What the model gets of a result with `content` and `structured` content: the value as
    /// JSON, and the image.
    async fn receive(
        content: Vec<ContentBlock>,
        structured: Option<Value>,
    ) -> (Option<Value>, Option<Image>) {
        let extractor = Arc::new(DocumentExtractor::new(None, None));
        let tools = McpTools::build(None, Some(extractor), vec![server("Files", &["get"])]);
        let mut result = CallToolResult::success(content);
        result.structured_content = structured;
        let db = crate::service::tools::test_db();
        let received = match tools.receive(&tools.servers[0], &db, result).await {
            Ok(received) => received,
            Err(_) => panic!("receiving failed"),
        };
        let value = received.value.map(|value| match value {
            ResultValue::Text(text) => json!({"text": text}),
            ResultValue::Json(json) => json!({"json": json}),
        });
        (value, received.image)
    }

    async fn value(content: Vec<ContentBlock>, structured: Option<Value>) -> Option<Value> {
        receive(content, structured).await.0
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::text(text)
    }

    fn blob(uri: &str, mime_type: Option<&str>, content: &[u8]) -> ContentBlock {
        let resource = ResourceContents::blob(BASE64.encode(content), uri);
        ContentBlock::resource(match mime_type {
            Some(mime_type) => resource.with_mime_type(mime_type),
            None => resource,
        })
    }

    #[tokio::test]
    async fn converts_results() {
        assert_eq!(
            value(vec![text("one"), text("two")], None).await,
            Some(json!({"text": "one\n\ntwo"}))
        );
        // Tools often return JSON as text.
        assert_eq!(
            value(vec![text(" [1, {\"a\": 2}]")], None).await,
            Some(json!({"json": [1, {"a": 2}]}))
        );
        assert_eq!(
            value(vec![text("{not JSON}")], None).await,
            Some(json!({"text": "{not JSON}"}))
        );
        assert_eq!(
            value(vec![text("42")], None).await,
            Some(json!({"text": "42"}))
        );
        assert_eq!(
            value(vec![text("summary")], Some(json!({"a": 1}))).await,
            Some(json!({"json": {"a": 1}}))
        );
        assert_eq!(value(Vec::new(), None).await, None);
    }

    #[tokio::test]
    async fn shows_the_first_image() {
        let png = image::test_png(2, 1, false);
        let other = image::test_png(3, 1, false);
        let (value, image) = receive(
            vec![
                text("Logo"),
                ContentBlock::image(BASE64.encode(&png), "image/png"),
                blob("x://other.png", Some("image/png"), &other),
            ],
            None,
        )
        .await;
        assert_eq!(
            value,
            Some(
                json!({"text": "Logo\n\n[Image: PNG image, 2 × 1 px, shown to you]\n\n\
                [Resource x://other.png (image/png) not shown, only the first image of a \
                result is]"})
            )
        );
        assert_eq!(image.unwrap().data, BASE64.encode(&png));

        // Also from a resource, and with structured content.
        let (value, image) = receive(
            vec![blob("x://logo", None, &png)],
            Some(json!({"name": "logo"})),
        )
        .await;
        assert_eq!(value, Some(json!({"json": {"name": "logo"}})));
        assert_eq!(image.unwrap().data, BASE64.encode(&png));
    }

    #[test]
    fn tells_file_kinds() {
        let kind = |mime_type: Option<&str>, content: &[u8]| match file_kind(mime_type, content) {
            Some(FileKind::Image) => "image",
            Some(FileKind::Document(mime_type)) => mime_type,
            None => "none",
        };
        let png = image::test_png(1, 1, false);
        // By the signature first, whatever the server declares
        assert_eq!(kind(Some("application/octet-stream"), &png), "image");
        assert_eq!(kind(Some("image/x-png"), &png), "image");
        assert_eq!(kind(Some("text/plain"), b"%PDF-1.7"), "application/pdf");
        // Else by the declared type, without parameters and in any case
        let junk = b"\r\n%PDF-1.7";
        assert_eq!(kind(Some("application/pdf"), junk), "application/pdf");
        assert_eq!(
            kind(Some("Application/PDF; charset=binary"), junk),
            "application/pdf"
        );
        assert_eq!(kind(Some("application/octet-stream"), junk), "none");
        assert_eq!(kind(Some("image/png"), b"data"), "none");
        assert_eq!(kind(None, b"data"), "none");
    }

    #[tokio::test]
    async fn describes_other_files() {
        let (value, image) = receive(
            vec![
                ContentBlock::image(BASE64.encode("<svg/>"), "image/svg+xml"),
                ContentBlock::image("not base64!", "image/png"),
                ContentBlock::image(BASE64.encode("\u{89}PNG broken"), "image/png"),
                blob("x://a.zip", Some("application/zip"), b"PK"),
                blob("x://a.bin", None, b"data"),
            ],
            None,
        )
        .await;
        assert_eq!(
            value,
            Some(json!({"text": "[Image (image/svg+xml) not shown]\n\n\
                [Image (image/png) not shown, it is not valid base64]\n\n\
                [Image (image/png) not shown]\n\n\
                [Resource x://a.zip (application/zip) not shown]\n\n\
                [Resource x://a.bin (binary) not shown]"}))
        );
        assert!(image.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn converts_documents() {
        const TEXT_PDF: &[u8] = include_bytes!("../../../tests/fixtures/text.pdf");
        let converted = "<!-- page 1 -->\n\nRepolupe PDF test The rate limit is 42 requests.";
        assert_eq!(
            value(
                vec![
                    text("Attachment 1"),
                    blob("x://a.pdf", Some("application/pdf"), TEXT_PDF)
                ],
                None
            )
            .await,
            Some(json!({"text": format!(
                "Attachment 1\n\n[Resource x://a.pdf (application/pdf), as Markdown]\n\n\
                {converted}"
            )}))
        );
        // Recognized without a MIME type, or with a generic one
        assert_eq!(
            value(vec![blob("x://a", None, TEXT_PDF)], None).await,
            Some(json!({"text": format!(
                "[Resource x://a (application/pdf), as Markdown]\n\n{converted}"
            )}))
        );
        assert_eq!(
            value(
                vec![blob("x://a", Some("application/octet-stream"), TEXT_PDF)],
                None
            )
            .await,
            Some(json!({"text": format!(
                "[Resource x://a (application/pdf), as Markdown]\n\n{converted}"
            )}))
        );
        assert_eq!(
            value(
                vec![blob(
                    "x://a.pdf",
                    Some("application/pdf"),
                    b"%PDF-1.7 broken"
                )],
                None
            )
            .await,
            Some(
                json!({"text": "[Resource x://a.pdf could not be converted to text. The \
                file could not be converted, it may be damaged or encrypted.]"})
            )
        );
    }

    #[test]
    fn shows_errors() {
        let mut failed = CallToolResult::error(Vec::new());
        assert_eq!(
            error_text(failed.clone()),
            "The tool failed without saying why."
        );
        failed.structured_content = Some(json!({"a": 1}));
        assert_eq!(error_text(failed.clone()), "{\n  \"a\": 1\n}");
        failed.content = vec![ContentBlock::text("x".repeat(MAX_OUTPUT_CHARS + 1))];
        assert!(error_text(failed).ends_with("[The result was cut at 40000 characters.]"));
    }
}
