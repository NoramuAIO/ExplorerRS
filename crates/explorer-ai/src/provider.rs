//! Hybrid AI provider adapters (`OpenAiCompat`, `Gemini`, `Claude`) and hierarchical
//! `ChunkedPlanner` for `ExplorerRS`.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use explorer_core::{AiLanguageMode, Locale};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::AiError;
use crate::plan::{Draft, OrganizationPlan, PlanOp};
use crate::redact::redact_for_cloud;
use crate::scanner::{ScanSnapshot, ScannedItem};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const SINGLE_REQUEST_LIMIT: usize = 500;
const CHUNK_SIZE: usize = 300;
const CLAUDE_TOOL_NAME: &str = "propose_organization_plan";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_CLAUDE_BASE_URL: &str = "https://api.anthropic.com/v1";

/// Supported AI provider wire protocols.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// `OpenAI`-compatible `/chat/completions` endpoint (`OpenAI`, Ollama, LM Studio, vLLM).
    OpenAiCompat,
    /// Google Gemini `generateContent` REST endpoint.
    Gemini,
    /// Anthropic Claude `/messages` tool-use REST endpoint.
    Claude,
}

/// Persisted non-secret configuration for an AI provider endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Stable provider identifier (also used as key suffix in `CredentialStore`).
    #[serde(with = "compact_str_serde")]
    pub id: CompactString,
    /// Wire protocol adapter to use.
    pub kind: ProviderKind,
    /// Base URL for the provider API (for example `http://localhost:11434/v1`).
    pub base_url: String,
    /// Model identifier (for example `gpt-4o-mini`, `llama3.2`, `gemini-2.5-flash`).
    pub model: String,
    /// `true` for local endpoints (Ollama, LM Studio) where bounded snippets stay unredacted.
    pub is_local: bool,
}

/// Built-in organization style presets guiding the AI folder taxonomy.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizationPreset {
    /// Balanced folder structure by document type, media, archives, and projects.
    #[default]
    GeneralCleanup,
    /// Aggressive sorting of installers, archives, receipts, and temporary downloads.
    DownloadsOrganizer,
    /// Group repositories, toolchains, specs, and logs while keeping atomic units intact.
    DeveloperWorkspace,
    /// Group photos, videos, audio, PDFs, and office documents by topic and format.
    MediaAndDocs,
}

/// Single scanned file or directory entry formatted for an AI planning prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptItem {
    /// Index into [`ScanSnapshot::roots`].
    pub root_index: usize,
    /// Forward-slash-delimited path relative to `roots[root_index]`.
    #[serde(with = "compact_str_serde")]
    pub rel_path: CompactString,
    /// `true` when the item is a directory.
    pub is_dir: bool,
    /// `true` when the directory is an atomic project or application unit.
    pub is_atomic_unit: bool,
    /// `true` when the filename matched ambiguous-name heuristics.
    pub is_ambiguous: bool,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Optional bounded content summary (redacted for cloud providers).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Structured input sent to [`AiProvider::propose_plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    /// Bounded batch of scanned items to organize.
    pub snapshot_items: Vec<PromptItem>,
    /// Active UI locale (`tr` or `en`).
    pub ui_locale: Locale,
    /// Language policy for proposed destination folder names.
    pub language_mode: AiLanguageMode,
    /// Selected organization style preset.
    pub preset: OrganizationPreset,
    /// Optional free-form user instruction appended to the system prompt.
    pub custom_instruction: Option<String>,
    /// Whether the provider may propose `move_and_rename` for ambiguous files.
    pub allow_rename_ambiguous: bool,
    /// Top-level category folders established by earlier chunks or existing folders.
    pub existing_categories: Vec<String>,
}

/// Structured AI organization plan returned by an [`AiProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAiPlan {
    /// Concise human-readable summary of the proposed organization.
    #[serde(default)]
    pub summary: String,
    /// Top-level category folders established or reused by this plan.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Proposed file and directory operations relative to `ScanSnapshot::roots`.
    pub ops: Vec<RawAiOp>,
}

/// Single operation in a [`RawAiPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RawAiOp {
    /// Create a target directory relative to `roots[root_index]`.
    CreateDir {
        /// Index into `ScanSnapshot::roots`.
        #[serde(default)]
        root_index: usize,
        /// Relative path of the directory to create.
        rel_path: String,
    },
    /// Move a file or directory without renaming it.
    Move {
        /// Index into `ScanSnapshot::roots`.
        #[serde(default)]
        root_index: usize,
        /// Relative source path.
        src_rel_path: String,
        /// Relative destination path.
        dst_rel_path: String,
        /// Human-readable rationale for the move.
        #[serde(default)]
        reason: String,
    },
    /// Move and rename an ambiguous file.
    MoveAndRename {
        /// Index into `ScanSnapshot::roots`.
        #[serde(default)]
        root_index: usize,
        /// Relative source path.
        src_rel_path: String,
        /// Relative destination path including the proposed new filename.
        dst_rel_path: String,
        /// Human-readable rationale for the move and rename.
        #[serde(default)]
        reason: String,
    },
}

/// Async adapter trait implemented by all local and cloud AI providers.
pub trait AiProvider: Send + Sync {
    /// Returns the provider's configured identifier.
    fn id(&self) -> &str;

    /// Returns `true` when the provider runs locally without sending data off-device.
    fn is_local(&self) -> bool;

    /// Requests a structured [`RawAiPlan`] for `req`.
    fn propose_plan<'a>(
        &'a self,
        req: &'a PlanRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>>;
}

/// Deterministic prompt payload serialized for provider requests and snapshot tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptPayload {
    /// System directive encoding locale, language mode, preset, and safety constraints.
    pub system_instruction: String,
    /// Items included in this planning batch (cloud snippets redacted).
    pub items: Vec<PromptItem>,
    /// Existing or previously established top-level categories to reuse.
    pub existing_categories: Vec<String>,
}

/// Builds a deterministic [`PromptPayload`] for `req`, redacting snippets whenever `!is_local`.
#[must_use]
pub fn build_prompt_payload(req: &PlanRequest, is_local: bool) -> PromptPayload {
    let items = req
        .snapshot_items
        .iter()
        .map(|item| {
            let snippet = item.snippet.as_deref().map(|raw| {
                if is_local {
                    raw.to_owned()
                } else {
                    redact_for_cloud(raw).into_owned()
                }
            });
            PromptItem {
                root_index: item.root_index,
                rel_path: item.rel_path.clone(),
                is_dir: item.is_dir,
                is_atomic_unit: item.is_atomic_unit,
                is_ambiguous: item.is_ambiguous,
                size: item.size,
                snippet,
            }
        })
        .collect();

    PromptPayload {
        system_instruction: build_system_instruction(req),
        items,
        existing_categories: req.existing_categories.clone(),
    }
}

fn build_system_instruction(req: &PlanRequest) -> String {
    let lang_directive = match (req.language_mode, req.ui_locale) {
        (AiLanguageMode::UiLanguage, Locale::Tr) => {
            "Language: Name all destination folders and rationales in Turkish (tr)."
        }
        (AiLanguageMode::UiLanguage, Locale::En) => {
            "Language: Name all destination folders and rationales in English (en)."
        }
        (AiLanguageMode::ExistingFolderLanguage, Locale::Tr) => {
            "Language: Match the language of existing folder names; default to Turkish (tr) when none exist."
        }
        (AiLanguageMode::ExistingFolderLanguage, Locale::En) => {
            "Language: Match the language of existing folder names; default to English (en) when none exist."
        }
    };

    let preset_directive = match req.preset {
        OrganizationPreset::GeneralCleanup => {
            "Preset: general_cleanup (group by broad purpose: Documents, Media, Archives, Projects)."
        }
        OrganizationPreset::DownloadsOrganizer => {
            "Preset: downloads_organizer (separate installers, archives, receipts, and documents)."
        }
        OrganizationPreset::DeveloperWorkspace => {
            "Preset: developer_workspace (keep atomic project units intact; group docs, scripts, and assets)."
        }
        OrganizationPreset::MediaAndDocs => {
            "Preset: media_and_docs (organize photos, videos, audio, PDFs, and office documents)."
        }
    };

    let rename_directive = if req.allow_rename_ambiguous {
        "Renaming: You may use `move_and_rename` only when `is_ambiguous` is true and a descriptive name is clear."
    } else {
        "Renaming: Never rename files; use `create_dir` and `move` only."
    };

    let mut out = format!(
        "You are ExplorerRS AI Organizer. Return strict JSON matching RawAiPlan {{ summary, categories, ops }}.\n\
         Allowed ops: create_dir, move, move_and_rename. Never delete files or split atomic units.\n\
         {lang_directive}\n\
         {preset_directive}\n\
         {rename_directive}"
    );

    if !req.existing_categories.is_empty() {
        out.push_str("\nReuse existing top-level categories when appropriate: ");
        out.push_str(&req.existing_categories.join(", "));
    }

    if let Some(custom) = req
        .custom_instruction
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("\nUser instruction: ");
        out.push_str(custom);
    }

    out
}

static SHARED_HTTP_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
static SHARED_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

fn shared_http_client() -> Result<Client, AiError> {
    let cached = SHARED_HTTP_CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .map_err(|err| err.to_string())
    });
    match cached {
        Ok(client) => Ok(client.clone()),
        Err(msg) => Err(AiError::InvalidResponse(format!(
            "failed to initialize shared HTTP client: {msg}"
        ))),
    }
}

fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, AiError> {
    let cached = SHARED_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| err.to_string())
    });
    match cached {
        Ok(rt) => Ok(rt),
        Err(msg) => Err(AiError::InvalidResponse(format!(
            "failed to initialize shared Tokio runtime: {msg}"
        ))),
    }
}

fn strip_json_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim_end_matches("```").trim()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim_end_matches("```").trim()
    } else {
        trimmed
    }
}

fn parse_raw_ai_plan(raw_json: &str) -> Result<RawAiPlan, AiError> {
    let cleaned = strip_json_fences(raw_json);
    serde_json::from_str::<RawAiPlan>(cleaned)
        .map_err(|err| AiError::InvalidResponse(format!("malformed AI plan JSON: {err}")))
}

/// `OpenAI`-compatible `/chat/completions` provider (works with `OpenAI`, Ollama, LM Studio, vLLM).
#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    config: ProviderConfig,
    api_key: Option<String>,
    client: Client,
}

impl OpenAiCompatProvider {
    /// Creates a new [`OpenAiCompatProvider`] with a shared `rustls` [`reqwest::Client`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::MissingCredentials`] if `!config.is_local` and `api_key` is missing/empty,
    /// or [`AiError::Http`] if the HTTP client cannot be constructed.
    pub fn new(config: ProviderConfig, api_key: Option<String>) -> Result<Self, AiError> {
        if !config.is_local && api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
            return Err(AiError::MissingCredentials(config.id.to_string()));
        }
        Ok(Self::with_client(config, api_key, shared_http_client()?))
    }

    /// Creates an [`OpenAiCompatProvider`] using a caller-supplied [`reqwest::Client`].
    #[must_use]
    pub fn with_client(config: ProviderConfig, api_key: Option<String>, client: Client) -> Self {
        Self {
            config,
            api_key,
            client,
        }
    }

    /// Builds the OpenAI-compatible `/chat/completions` JSON request body.
    #[must_use]
    pub fn build_request_body(&self, req: &PlanRequest) -> Value {
        let payload = build_prompt_payload(req, self.config.is_local);
        let user_json = serde_json::to_string(&json!({
            "existing_categories": payload.existing_categories,
            "items": payload.items,
        }))
        .unwrap_or_default();

        json!({
            "model": self.config.model,
            "temperature": 0.1,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": payload.system_instruction },
                { "role": "user", "content": user_json },
            ]
        })
    }

    /// Parses an `OpenAI` `/chat/completions` JSON response body into a [`RawAiPlan`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::InvalidResponse`] if the envelope or inner JSON is malformed.
    pub fn parse_response_str(raw: &str) -> Result<RawAiPlan, AiError> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|err| AiError::InvalidResponse(format!("invalid OpenAI JSON: {err}")))?;
        let content = root
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AiError::InvalidResponse(
                    "missing choices[0].message.content in OpenAI response".to_owned(),
                )
            })?;
        parse_raw_ai_plan(content)
    }
}

impl AiProvider for OpenAiCompatProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn is_local(&self) -> bool {
        self.config.is_local
    }

    fn propose_plan<'a>(
        &'a self,
        req: &'a PlanRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>> {
        Box::pin(async move {
            let base = self.config.base_url.trim_end_matches('/');
            let url = format!("{base}/chat/completions");
            let body = self.build_request_body(req);

            let mut builder = self.client.post(&url).json(&body);
            if let Some(key) = self
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
            {
                builder = builder.bearer_auth(key);
            }

            let resp = builder.send().await?;
            let status = resp.status();
            let text = resp.text().await?;
            if !status.is_success() {
                return Err(AiError::InvalidResponse(format!(
                    "OpenAI-compatible endpoint returned HTTP {status}: {text}"
                )));
            }
            Self::parse_response_str(&text)
        })
    }
}

/// Google Gemini `generateContent` REST provider.
#[derive(Debug, Clone)]
pub struct GeminiProvider {
    config: ProviderConfig,
    api_key: String,
    client: Client,
}

impl GeminiProvider {
    /// Creates a new [`GeminiProvider`] with a shared `rustls` [`reqwest::Client`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::MissingCredentials`] if `api_key` is empty, or [`AiError::Http`] on client failure.
    pub fn new(config: ProviderConfig, api_key: String) -> Result<Self, AiError> {
        if api_key.trim().is_empty() {
            return Err(AiError::MissingCredentials(config.id.to_string()));
        }
        Ok(Self::with_client(config, api_key, shared_http_client()?))
    }

    /// Creates a [`GeminiProvider`] using a caller-supplied [`reqwest::Client`].
    #[must_use]
    pub fn with_client(config: ProviderConfig, api_key: String, client: Client) -> Self {
        Self {
            config,
            api_key,
            client,
        }
    }

    /// Builds the Gemini `generateContent` JSON request body.
    #[must_use]
    pub fn build_request_body(&self, req: &PlanRequest) -> Value {
        let payload = build_prompt_payload(req, false);
        let user_json = serde_json::to_string(&json!({
            "existing_categories": payload.existing_categories,
            "items": payload.items,
        }))
        .unwrap_or_default();

        json!({
            "systemInstruction": {
                "parts": [{ "text": payload.system_instruction }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": user_json }]
            }],
            "generationConfig": {
                "temperature": 0.1,
                "responseMimeType": "application/json"
            }
        })
    }

    /// Parses a Gemini `generateContent` JSON response body into a [`RawAiPlan`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::InvalidResponse`] if the envelope or inner JSON is malformed.
    pub fn parse_response_str(raw: &str) -> Result<RawAiPlan, AiError> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|err| AiError::InvalidResponse(format!("invalid Gemini JSON: {err}")))?;
        let text = root
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AiError::InvalidResponse(
                    "missing candidates[0].content.parts[0].text in Gemini response".to_owned(),
                )
            })?;
        parse_raw_ai_plan(text)
    }
}

impl AiProvider for GeminiProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn is_local(&self) -> bool {
        self.config.is_local
    }

    fn propose_plan<'a>(
        &'a self,
        req: &'a PlanRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>> {
        Box::pin(async move {
            let base = if self.config.base_url.trim().is_empty() {
                DEFAULT_GEMINI_BASE_URL
            } else {
                self.config.base_url.trim_end_matches('/')
            };
            let url = format!("{base}/models/{}:generateContent", self.config.model);
            let body = self.build_request_body(req);

            let resp = self
                .client
                .post(&url)
                .header("x-goog-api-key", self.api_key.trim())
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            let text = resp.text().await?;
            if !status.is_success() {
                return Err(AiError::InvalidResponse(format!(
                    "Gemini endpoint returned HTTP {status}: {text}"
                )));
            }
            Self::parse_response_str(&text)
        })
    }
}

/// Anthropic Claude `/messages` REST provider using forced structured tool use.
#[derive(Debug, Clone)]
pub struct ClaudeProvider {
    config: ProviderConfig,
    api_key: String,
    client: Client,
}

impl ClaudeProvider {
    /// Creates a new [`ClaudeProvider`] with a shared `rustls` [`reqwest::Client`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::MissingCredentials`] if `api_key` is empty, or [`AiError::Http`] on client failure.
    pub fn new(config: ProviderConfig, api_key: String) -> Result<Self, AiError> {
        if api_key.trim().is_empty() {
            return Err(AiError::MissingCredentials(config.id.to_string()));
        }
        Ok(Self::with_client(config, api_key, shared_http_client()?))
    }

    /// Creates a [`ClaudeProvider`] using a caller-supplied [`reqwest::Client`].
    #[must_use]
    pub fn with_client(config: ProviderConfig, api_key: String, client: Client) -> Self {
        Self {
            config,
            api_key,
            client,
        }
    }

    /// Builds the Anthropic `/messages` JSON request body with forced `tool_choice`.
    #[must_use]
    pub fn build_request_body(&self, req: &PlanRequest) -> Value {
        let payload = build_prompt_payload(req, false);
        let user_json = serde_json::to_string(&json!({
            "existing_categories": payload.existing_categories,
            "items": payload.items,
        }))
        .unwrap_or_default();

        json!({
            "model": self.config.model,
            "max_tokens": claude_max_tokens_for_model(&self.config.model),
            "system": payload.system_instruction,
            "tools": [{
                "name": CLAUDE_TOOL_NAME,
                "description": "Propose a structured folder organization plan.",
                "input_schema": claude_plan_input_schema(),
            }],
            "tool_choice": {
                "type": "tool",
                "name": CLAUDE_TOOL_NAME,
            },
            "messages": [{
                "role": "user",
                "content": user_json,
            }]
        })
    }

    /// Parses an Anthropic `/messages` JSON response body into a [`RawAiPlan`].
    ///
    /// # Errors
    ///
    /// Returns [`AiError::InvalidResponse`] if no matching `tool_use` block is found or its `input`
    /// cannot be deserialized into [`RawAiPlan`].
    pub fn parse_response_str(raw: &str) -> Result<RawAiPlan, AiError> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|err| AiError::InvalidResponse(format!("invalid Claude JSON: {err}")))?;
        if root.get("stop_reason").and_then(Value::as_str) == Some("max_tokens") {
            return Err(AiError::InvalidResponse(
                "Claude response truncated at max_tokens limit; try a smaller folder or fewer items"
                    .to_owned(),
            ));
        }
        let blocks = root
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AiError::InvalidResponse("missing content array in Claude response".to_owned())
            })?;

        let tool_input = blocks
            .iter()
            .find(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("name").and_then(Value::as_str) == Some(CLAUDE_TOOL_NAME)
            })
            .and_then(|block| block.get("input"))
            .ok_or_else(|| {
                AiError::InvalidResponse(format!(
                    "missing `{CLAUDE_TOOL_NAME}` tool_use block in Claude response"
                ))
            })?;

        serde_json::from_value::<RawAiPlan>(tool_input.clone())
            .map_err(|err| AiError::InvalidResponse(format!("malformed Claude tool input: {err}")))
    }
}

fn claude_plan_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": { "type": "string" },
            "categories": {
                "type": "array",
                "items": { "type": "string" }
            },
            "ops": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": ["create_dir", "move", "move_and_rename"]
                        },
                        "root_index": { "type": "integer" },
                        "rel_path": { "type": "string" },
                        "src_rel_path": { "type": "string" },
                        "dst_rel_path": { "type": "string" },
                        "reason": { "type": "string" }
                    },
                    "required": ["op"]
                }
            }
        },
        "required": ["ops"]
    })
}

impl AiProvider for ClaudeProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn is_local(&self) -> bool {
        self.config.is_local
    }

    fn propose_plan<'a>(
        &'a self,
        req: &'a PlanRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>> {
        Box::pin(async move {
            let base = if self.config.base_url.trim().is_empty() {
                DEFAULT_CLAUDE_BASE_URL
            } else {
                self.config.base_url.trim_end_matches('/')
            };
            let url = format!("{base}/messages");
            let body = self.build_request_body(req);

            let resp = self
                .client
                .post(&url)
                .header("x-api-key", self.api_key.trim())
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            let text = resp.text().await?;
            if !status.is_success() {
                return Err(AiError::InvalidResponse(format!(
                    "Claude endpoint returned HTTP {status}: {text}"
                )));
            }
            Self::parse_response_str(&text)
        })
    }
}

/// Options controlling [`ChunkedPlanner::plan_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlannerOptions {
    /// Active UI locale (`tr` or `en`).
    pub ui_locale: Locale,
    /// Language policy for proposed destination folder names.
    pub language_mode: AiLanguageMode,
    /// Selected organization preset.
    pub preset: OrganizationPreset,
    /// Optional user-provided custom instruction.
    pub custom_instruction: Option<String>,
    /// Whether ambiguous files may be renamed during organization.
    pub allow_rename_ambiguous: bool,
    /// Pre-existing top-level category folders in the target root.
    pub existing_categories: Vec<String>,
}

/// Hierarchical planner that splits large snapshots (`> 500` items) into `300`-item chunks
/// and shares established top-level category folders across chunks.
#[derive(Debug, Copy, Clone, Default)]
pub struct ChunkedPlanner;

impl ChunkedPlanner {
    /// Generates an unvalidated [`OrganizationPlan<Draft>`] for `snapshot` using `provider`.
    ///
    /// - When `snapshot.items.len() <= 500`, sends a single [`PlanRequest`].
    /// - When `snapshot.items.len() > 500`, clusters items by extension/parent and splits into
    ///   `300`-item chunks, passing established top-level categories forward via
    ///   [`PlanRequest::existing_categories`].
    /// - When `!provider.is_local()`, all snippets are redacted via [`redact_for_cloud`] before
    ///   leaving the process.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::Cancelled`] if `cancel` is set, or propagates provider/JSON errors.
    pub fn plan_snapshot(
        provider: &dyn AiProvider,
        snapshot: &ScanSnapshot,
        opts: &PlannerOptions,
        include_snippets: bool,
        cancel: &AtomicBool,
    ) -> Result<OrganizationPlan<Draft>, AiError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }

        let prompt_items = build_prompt_items(snapshot, include_snippets, provider.is_local());
        let chunks = if prompt_items.len() <= SINGLE_REQUEST_LIMIT {
            vec![prompt_items]
        } else {
            cluster_and_chunk(prompt_items, CHUNK_SIZE)
        };

        let rt = shared_runtime()?;

        let mut categories = dedup_categories(&opts.existing_categories);
        let mut all_ops = Vec::new();
        let mut summaries = Vec::new();

        for chunk in chunks {
            if cancel.load(Ordering::Relaxed) {
                return Err(AiError::Cancelled);
            }

            let req = PlanRequest {
                snapshot_items: chunk,
                ui_locale: opts.ui_locale,
                language_mode: opts.language_mode,
                preset: opts.preset,
                custom_instruction: opts.custom_instruction.clone(),
                allow_rename_ambiguous: opts.allow_rename_ambiguous,
                existing_categories: categories.clone(),
            };

            let raw_plan = block_on_provider(rt, provider.propose_plan(&req))?;
            if !raw_plan.summary.trim().is_empty() {
                summaries.push(raw_plan.summary.trim().to_owned());
            }
            extend_categories_from_plan(&mut categories, &raw_plan);
            convert_raw_ops(&snapshot.roots, &raw_plan.ops, &mut all_ops)?;
        }

        let summary = summaries.join(" | ");
        Ok(OrganizationPlan::with_summary(all_ops, summary))
    }
}

fn block_on_provider<F>(rt: &tokio::runtime::Runtime, fut: F) -> Result<RawAiPlan, AiError>
where
    F: Future<Output = Result<RawAiPlan, AiError>> + Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope.spawn(|| rt.block_on(fut)).join().map_err(|_| {
                AiError::InvalidResponse("provider runtime thread panicked".to_owned())
            })
        })?
    } else {
        rt.block_on(fut)
    }
}

mod compact_str_serde {
    use compact_str::CompactString;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &CompactString, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(value.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<CompactString, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(CompactString::from(s))
    }
}

fn build_prompt_items(
    snapshot: &ScanSnapshot,
    include_snippets: bool,
    is_local: bool,
) -> Vec<PromptItem> {
    snapshot
        .items
        .iter()
        .map(|item| {
            let snippet = if include_snippets {
                item.local_summary.as_deref().map(|raw| {
                    if is_local {
                        raw.to_owned()
                    } else {
                        redact_for_cloud(raw).into_owned()
                    }
                })
            } else {
                None
            };

            PromptItem {
                root_index: item.root_index,
                rel_path: item.rel_path.clone(),
                is_dir: item.is_dir,
                is_atomic_unit: item.is_atomic_unit,
                is_ambiguous: item.is_ambiguous,
                size: item.size,
                snippet,
            }
        })
        .collect()
}

fn cluster_key(item: &PromptItem) -> (usize, String, String) {
    let path = item.rel_path.as_str();
    let parent = path
        .rsplit_once('/')
        .map_or_else(String::new, |(p, _)| p.to_ascii_lowercase());
    let ext = path
        .rsplit_once('.')
        .map_or_else(String::new, |(_, e)| e.to_ascii_lowercase());
    (item.root_index, ext, parent)
}

fn cluster_and_chunk(items: Vec<PromptItem>, chunk_size: usize) -> Vec<Vec<PromptItem>> {
    let mut grouped: BTreeMap<(usize, String, String), Vec<PromptItem>> = BTreeMap::new();
    for item in items {
        grouped.entry(cluster_key(&item)).or_default().push(item);
    }

    let mut ordered = Vec::new();
    for (_, mut group) in grouped {
        ordered.append(&mut group);
    }

    ordered
        .chunks(chunk_size)
        .map(<[PromptItem]>::to_vec)
        .collect()
}

fn dedup_categories(initial: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cat in initial {
        let trimmed = cat.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn top_level_segment(rel_path: &str) -> Option<&str> {
    rel_path
        .trim_matches('/')
        .split('/')
        .next()
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
}

fn extend_categories_from_plan(categories: &mut Vec<String>, plan: &RawAiPlan) {
    let mut seen: HashSet<String> = categories.iter().map(|c| c.to_ascii_lowercase()).collect();

    for cat in &plan.categories {
        let trimmed = cat.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            categories.push(trimmed.to_owned());
        }
    }

    for op in &plan.ops {
        let candidate = match op {
            RawAiOp::CreateDir { rel_path, .. } => top_level_segment(rel_path),
            RawAiOp::Move { dst_rel_path, .. } | RawAiOp::MoveAndRename { dst_rel_path, .. } => {
                if dst_rel_path.contains('/') {
                    top_level_segment(dst_rel_path)
                } else {
                    None
                }
            }
        };
        if let Some(cat) = candidate
            && seen.insert(cat.to_ascii_lowercase())
        {
            categories.push(cat.to_owned());
        }
    }
}

fn resolve_rel_path(
    roots: &[PathBuf],
    root_index: usize,
    rel_path: &str,
) -> Result<PathBuf, AiError> {
    let root = roots.get(root_index).ok_or_else(|| {
        AiError::InvalidResponse(format!("invalid root_index {root_index} in AI plan"))
    })?;
    let mut out = root.clone();
    for part in rel_path.split(['/', '\\']) {
        if !part.is_empty() {
            out.push(part);
        }
    }
    Ok(out)
}

fn convert_raw_ops(
    roots: &[PathBuf],
    raw_ops: &[RawAiOp],
    out: &mut Vec<PlanOp>,
) -> Result<(), AiError> {
    for raw_op in raw_ops {
        let op = match raw_op {
            RawAiOp::CreateDir {
                root_index,
                rel_path,
            } => PlanOp::CreateDir {
                path: resolve_rel_path(roots, *root_index, rel_path)?,
            },
            RawAiOp::Move {
                root_index,
                src_rel_path,
                dst_rel_path,
                reason,
            } => PlanOp::Move {
                src: resolve_rel_path(roots, *root_index, src_rel_path)?,
                dst: resolve_rel_path(roots, *root_index, dst_rel_path)?,
                reason: reason.clone(),
            },
            RawAiOp::MoveAndRename {
                root_index,
                src_rel_path,
                dst_rel_path,
                reason,
            } => PlanOp::MoveAndRename {
                src: resolve_rel_path(roots, *root_index, src_rel_path)?,
                dst: resolve_rel_path(roots, *root_index, dst_rel_path)?,
                reason: reason.clone(),
            },
        };
        out.push(op);
    }
    Ok(())
}

/// Ensures `ScannedItem` and `Path` remain referenced cleanly for callers inspecting snapshots.
#[must_use]
pub fn item_display_name(item: &ScannedItem) -> &str {
    Path::new(item.rel_path.as_str())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(item.rel_path.as_str())
}

fn claude_max_tokens_for_model(model: &str) -> u32 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-3-7")
        || lower.contains("claude-sonnet-4")
        || lower.contains("claude-opus-4")
        || lower.contains("claude-haiku-4")
    {
        16_384
    } else {
        8_192
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_deterministic_prompt_payload_and_redacts_snippets_for_cloud_only() {
        let req = PlanRequest {
            snapshot_items: vec![
                PromptItem {
                    root_index: 0,
                    rel_path: CompactString::from("notlar.txt"),
                    is_dir: false,
                    is_atomic_unit: false,
                    is_ambiguous: true,
                    size: 128,
                    snippet: Some("Meeting notes api_key=sk-live1234567890abcdef".to_owned()),
                },
                PromptItem {
                    root_index: 0,
                    rel_path: CompactString::from("scan_001.pdf"),
                    is_dir: false,
                    is_atomic_unit: false,
                    is_ambiguous: true,
                    size: 4096,
                    snippet: Some("IBAN TR330006100519786457841326".to_owned()),
                },
            ],
            ui_locale: Locale::Tr,
            language_mode: AiLanguageMode::UiLanguage,
            preset: OrganizationPreset::GeneralCleanup,
            custom_instruction: Some("Faturalari ayir".to_owned()),
            allow_rename_ambiguous: true,
            existing_categories: vec!["Belgeler".to_owned()],
        };

        let cloud_payload = build_prompt_payload(&req, false);
        let local_payload = build_prompt_payload(&req, true);

        assert!(cloud_payload.system_instruction.contains("(tr)"));
        assert!(
            !cloud_payload.items[0]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("sk-live1234567890abcdef")
        );
        assert!(
            cloud_payload.items[0]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("[REDACTED]")
        );
        assert!(
            local_payload.items[0]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("sk-live1234567890abcdef")
        );
        assert!(
            local_payload.items[1]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("TR330006100519786457841326")
        );

        let en_req = PlanRequest {
            ui_locale: Locale::En,
            ..req
        };
        let en_payload = build_prompt_payload(&en_req, false);
        assert!(en_payload.system_instruction.contains("(en)"));

        insta::with_settings!({ sort_maps => true }, {
            insta::assert_yaml_snapshot!(
                "prompt_payload_cloud_vs_local",
                json!({
                    "cloud": cloud_payload,
                    "local": local_payload,
                })
            );
        });
    }

    #[test]
    fn parses_openai_gemini_and_claude_structured_json_responses() {
        let openai_ok = r#"{
            "choices": [{
                "message": {
                    "content": "{\"summary\":\"Organized\",\"categories\":[\"Docs\"],\"ops\":[{\"op\":\"create_dir\",\"root_index\":0,\"rel_path\":\"Docs\"},{\"op\":\"move\",\"root_index\":0,\"src_rel_path\":\"a.pdf\",\"dst_rel_path\":\"Docs/a.pdf\",\"reason\":\"pdf\"}]}"
                }
            }]
        }"#;
        let parsed_openai = OpenAiCompatProvider::parse_response_str(openai_ok)
            .expect("valid OpenAI response parses");
        assert_eq!(parsed_openai.ops.len(), 2);
        assert_eq!(parsed_openai.categories, vec!["Docs"]);

        let gemini_ok = r#"{
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": "{\"summary\":\"Gemini plan\",\"categories\":[\"Media\"],\"ops\":[{\"op\":\"move_and_rename\",\"root_index\":0,\"src_rel_path\":\"IMG_001.jpg\",\"dst_rel_path\":\"Media/vacation.jpg\",\"reason\":\"photo\"}]}"
                    }]
                }
            }]
        }"#;
        let parsed_gemini =
            GeminiProvider::parse_response_str(gemini_ok).expect("valid Gemini response parses");
        assert_eq!(parsed_gemini.ops.len(), 1);
        assert_eq!(parsed_gemini.categories, vec!["Media"]);

        let claude_ok = r#"{
            "content": [{
                "type": "tool_use",
                "name": "propose_organization_plan",
                "input": {
                    "summary": "Claude plan",
                    "categories": ["Projects"],
                    "ops": [{
                        "op": "move",
                        "root_index": 0,
                        "src_rel_path": "notes.md",
                        "dst_rel_path": "Projects/notes.md",
                        "reason": "project note"
                    }]
                }
            }]
        }"#;
        let parsed_claude =
            ClaudeProvider::parse_response_str(claude_ok).expect("valid Claude response parses");
        assert_eq!(parsed_claude.ops.len(), 1);
        assert_eq!(parsed_claude.categories, vec!["Projects"]);

        assert!(matches!(
            OpenAiCompatProvider::parse_response_str("{not valid json"),
            Err(AiError::InvalidResponse(_))
        ));
        assert!(matches!(
            GeminiProvider::parse_response_str(
                r#"{"candidates":[{"content":{"parts":[{"text":"{bad"}]}}]}"#
            ),
            Err(AiError::InvalidResponse(_))
        ));
        assert!(matches!(
            ClaudeProvider::parse_response_str(r#"{"content":[{"type":"text","text":"oops"}]}"#),
            Err(AiError::InvalidResponse(_))
        ));
    }

    #[test]
    fn provider_is_local_and_claude_max_tokens_match_model_limits() {
        let local_cfg = ProviderConfig {
            id: CompactString::new("ollama"),
            kind: ProviderKind::OpenAiCompat,
            base_url: "http://localhost:11434/v1".to_owned(),
            model: "llama3.2".to_owned(),
            is_local: true,
        };
        let local_provider = OpenAiCompatProvider::new(local_cfg, None).expect("ollama provider");
        assert!(local_provider.is_local());

        let cloud_cfg = ProviderConfig {
            id: CompactString::new("openai"),
            kind: ProviderKind::OpenAiCompat,
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-4o-mini".to_owned(),
            is_local: false,
        };
        let cloud_provider = OpenAiCompatProvider::new(cloud_cfg, Some("sk-test".to_owned()))
            .expect("openai provider");
        assert!(!cloud_provider.is_local());

        assert_eq!(claude_max_tokens_for_model("claude-3-5-haiku-latest"), 8192);
        assert_eq!(
            claude_max_tokens_for_model("claude-sonnet-4-20250514"),
            16384
        );
    }
}
