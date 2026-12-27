//! Swarm-backed skill marketplace installer.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::tool::{Tool, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
struct SourceList {
    #[serde(default)]
    sources: Vec<MarketplaceSource>,
}

#[derive(Debug, Deserialize)]
struct MarketplaceSource {
    id: String,
    source_type: String,
    location: String,
    #[serde(default)]
    is_default: bool,
}

#[derive(Debug, Deserialize)]
struct CatalogListing {
    #[serde(default)]
    skills: Vec<CatalogSkill>,
    #[serde(default)]
    errors: Vec<CatalogError>,
}

#[derive(Debug, Deserialize)]
struct CatalogError {
    marketplace_id: String,
    error: String,
}

#[derive(Debug, Deserialize)]
struct CatalogSkill {
    marketplace_id: String,
    marketplace_name: String,
    name: String,
    version: String,
    description: String,
    #[serde(default)]
    tags: Vec<String>,
    content_type: String,
}

/// The catalogue entry; the text to review comes from `/content`, because
/// this response's preview is cut short.
#[derive(Debug, Deserialize)]
struct SkillDetail {
    skill: CatalogSkill,
}

// The install-package body (`SkillPackageBody`) is the shared catalog
// contract; dyson-common owns the definition so swarm (producer) and dyson
// (consumer) can't drift on it. The display structs above
// (CatalogSkill/CatalogListing/SkillDetail) stay local: swarm's listing view
// is dyson-specific (CatalogListing isn't in the shared crate) and
// dyson-common's CatalogSkill carries extra required fields (license,
// min_dyson_version) that dyson's display path neither needs nor deserializes.
use dyson_common::marketplace::SkillPackageBody;

#[derive(Debug, Serialize)]
pub struct SkillInstallOutcome {
    pub installed: bool,
    pub version: String,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct SkillRemoveOutcome {
    pub uninstalled: bool,
    pub skill: String,
}

#[derive(Debug)]
pub enum SkillInstallError {
    AlreadyInstalled { current_version: Option<String> },
    Invalid(String),
    Workspace(dyson_core::error::DysonError),
}

#[derive(Debug)]
pub enum SkillRemoveError {
    Invalid(String),
    NotInstalled,
    Workspace(dyson_core::error::DysonError),
}

impl From<dyson_core::error::DysonError> for SkillInstallError {
    fn from(value: dyson_core::error::DysonError) -> Self {
        Self::Workspace(value)
    }
}

impl From<dyson_core::error::DysonError> for SkillRemoveError {
    fn from(value: dyson_core::error::DysonError) -> Self {
        Self::Workspace(value)
    }
}

pub struct SkillMarketplaceTool;

#[async_trait]
impl Tool for SkillMarketplaceTool {
    fn name(&self) -> &str {
        "skill_marketplace"
    }

    fn description(&self) -> &str {
        "List, inspect, and install SKILL.md skills from the Swarm-hosted skill marketplace. \
         Installed skills are written into the local workspace under skills/<name>/ and can be \
         loaded with load_skill after reload."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["list_sources", "list", "show", "install", "update", "remove"],
                    "description": "Marketplace operation."
                },
                "marketplace": {
                    "type": "string",
                    "description": "Marketplace id, required for show/install/update."
                },
                "skill": {
                    "type": "string",
                    "description": "Skill name, required for show/install/update/remove."
                },
                "sha256": {
                    "type": "string",
                    "description": "Reviewed 64-character hex SHA-256 digest, given on the last page of op='show'. Required for published agent skills ('agent-*') and verified on install/update whenever provided."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "For show: byte offset to continue a long SKILL.md from, as the previous page said."
                },
                "revision": {
                    "type": "string",
                    "description": "For show with an offset: the revision the previous page gave."
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing local skill on install."
                }
            },
            "required": ["op"]
        })
    }

    async fn run(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> dyson_core::error::Result<ToolOutput> {
        let op = input["op"].as_str().unwrap_or("").trim();
        let marketplace = input["marketplace"].as_str().unwrap_or("").trim();
        let skill = input["skill"].as_str().unwrap_or("").trim();
        let sha256 = input.get("sha256").and_then(serde_json::Value::as_str);
        let force = input["force"].as_bool().unwrap_or(false);
        match op {
            "list_sources" => list_sources().await,
            "list" => list_skills().await,
            "show" => {
                let offset = input["offset"].as_u64().unwrap_or(0);
                let revision = input["revision"].as_str().unwrap_or("").trim();
                show_skill(marketplace, skill, offset, revision).await
            }
            "install" => install_skill(ctx, marketplace, skill, sha256, force).await,
            "update" => install_skill(ctx, marketplace, skill, sha256, true).await,
            "remove" => remove_skill(ctx, skill).await,
            "" => Ok(ToolOutput::error("'op' is required")),
            other => Ok(ToolOutput::error(format!(
                "Unknown op '{other}'. Use list_sources, list, show, install, update, or remove."
            ))),
        }
    }
}

async fn list_sources() -> dyson_core::error::Result<ToolOutput> {
    let sources: SourceList = swarm_get("skill-marketplaces").await?;
    if sources.sources.is_empty() {
        return Ok(ToolOutput::success(
            "No Swarm skill marketplaces configured.",
        ));
    }
    let mut out = String::from("Swarm skill marketplaces:\n");
    for source in sources.sources {
        let default = if source.is_default { " default" } else { "" };
        out.push_str(&format!(
            "- {} ({}){}: {}\n",
            source.id, source.source_type, default, source.location
        ));
    }
    Ok(ToolOutput::success(out))
}

async fn list_skills() -> dyson_core::error::Result<ToolOutput> {
    let listing: CatalogListing = swarm_get("skill-marketplaces/skills").await?;
    let mut out = String::new();
    if listing.skills.is_empty() {
        out.push_str("No marketplace skills available.\n");
    } else {
        out.push_str("Available marketplace skills:\n");
        for skill in listing.skills {
            let tags = if skill.tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", skill.tags.join(", "))
            };
            out.push_str(&format!(
                "- {}/{} v{}{}: {}\n",
                skill.marketplace_id, skill.name, skill.version, tags, skill.description
            ));
        }
    }
    if !listing.errors.is_empty() {
        out.push_str("\nMarketplace errors:\n");
        for err in listing.errors {
            out.push_str(&format!("- {}: {}\n", err.marketplace_id, err.error));
        }
    }
    Ok(ToolOutput::success(out))
}

/// Bytes of a SKILL.md shown per call; well under the tool output cap, so
/// nothing after this cuts the text again.
const SHOW_PAGE_BYTES: usize = 24 * 1024;

async fn show_skill(
    marketplace: &str,
    skill: &str,
    offset: u64,
    revision: &str,
) -> dyson_core::error::Result<ToolOutput> {
    if marketplace.is_empty() || skill.is_empty() {
        return Ok(ToolOutput::error(
            "'marketplace' and 'skill' are required for show",
        ));
    }
    let path = format!(
        "skill-marketplaces/{}/skills/{}",
        url_component(marketplace),
        url_component(skill)
    );
    let detail: SkillDetail = swarm_get(&path).await?;
    let package: SkillPackageBody =
        swarm_get(&skill_content_path(marketplace, skill, None)).await?;
    let page = match review_page(&package.skill_md, offset, revision) {
        Ok(page) => page,
        Err(message) => return Ok(ToolOutput::error(message)),
    };
    Ok(ToolOutput::success(format!(
        "{} / {} v{}\n{}\ncontent: {}\n\n{page}",
        detail.skill.marketplace_name,
        detail.skill.name,
        detail.skill.version,
        detail.skill.description,
        detail.skill.content_type,
    )))
}

/// One page of `skill_md` for review.  The digest `install` pins is given
/// only with the page that reaches the end, so it always covers text that was
/// shown; `revision` keeps the pages of one review on one version.
fn review_page(skill_md: &str, offset: u64, revision: &str) -> Result<String, String> {
    let sha256 = sha256_hex(skill_md.as_bytes());
    let current = &sha256[..12];
    let total = skill_md.len();
    if offset > 0 && !revision.eq_ignore_ascii_case(current) {
        return Err(
            "The skill changed since that page, or `revision` is missing. Run op='show' again from the start.".into(),
        );
    }
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let Some(rest) = skill_md.get(start..) else {
        return Err(format!(
            "`offset` is not a page start; the skill has {total} bytes"
        ));
    };
    let shown = crate::util::truncate_to_char_boundary(rest, SHOW_PAGE_BYTES);
    let end = start + shown.len();
    let position = format!("SKILL.md, bytes {start} to {end} of {total}:\n{shown}");
    Ok(if end < total {
        format!(
            "{position}\n\n[{} bytes not shown. Continue with op='show', offset={end}, revision='{current}'. The sha256 to install with is on the last page.]",
            total - end
        )
    } else {
        format!("{position}\n\n[End of SKILL.md. sha256: {sha256}]")
    })
}

async fn install_skill(
    ctx: &ToolContext,
    marketplace: &str,
    skill: &str,
    sha256: Option<&str>,
    force: bool,
) -> dyson_core::error::Result<ToolOutput> {
    if marketplace.is_empty() || skill.is_empty() {
        return Ok(ToolOutput::error(
            "'marketplace' and 'skill' are required for install",
        ));
    }
    let expected_sha256 = match normalize_expected_sha256(marketplace, sha256) {
        Ok(expected) => expected,
        Err(msg) => return Ok(ToolOutput::error(msg)),
    };
    let body_path = skill_content_path(marketplace, skill, expected_sha256);
    let package: SkillPackageBody = swarm_get(&body_path).await?;
    let ws = ctx.workspace("skill_marketplace")?;
    match install_skill_package_to_workspace_pinned(
        ws,
        marketplace,
        skill,
        package,
        force,
        expected_sha256,
    )
    .await
    {
        Ok(_outcome) => Ok(ToolOutput::success(format!(
            "Installed skill '{}' from marketplace '{}'. It is available at skills/{}/SKILL.md and will appear in <available_skills> after reload.",
            skill, marketplace, skill
        ))),
        Err(SkillInstallError::AlreadyInstalled { .. }) => Ok(ToolOutput::error(format!(
            "Skill '{}' already exists. Use op='update' or force=true to overwrite.",
            skill
        ))),
        Err(SkillInstallError::Invalid(msg)) => Ok(ToolOutput::error(msg)),
        Err(SkillInstallError::Workspace(err)) => Err(err),
    }
}

pub async fn install_skill_package_to_workspace(
    workspace: &crate::workspace::WorkspaceHandle,
    marketplace: &str,
    skill: &str,
    package: SkillPackageBody,
    force: bool,
) -> Result<SkillInstallOutcome, SkillInstallError> {
    install_skill_package_to_workspace_pinned(workspace, marketplace, skill, package, force, None)
        .await
}

async fn install_skill_package_to_workspace_pinned(
    workspace: &crate::workspace::WorkspaceHandle,
    marketplace: &str,
    skill: &str,
    package: SkillPackageBody,
    force: bool,
    expected_sha256: Option<&str>,
) -> Result<SkillInstallOutcome, SkillInstallError> {
    if package.marketplace_id != marketplace {
        return Err(SkillInstallError::Invalid(format!(
            "Marketplace response id mismatch: requested '{}', returned '{}'",
            marketplace, package.marketplace_id
        )));
    }
    if package.name != skill {
        return Err(SkillInstallError::Invalid(format!(
            "Marketplace skill name mismatch: requested '{}', returned '{}'",
            skill, package.name
        )));
    }
    if !is_valid_skill_name(&package.name) {
        return Err(SkillInstallError::Invalid(format!(
            "Marketplace returned invalid skill name '{}'",
            package.name
        )));
    }
    let computed = sha256_hex(package.skill_md.as_bytes());
    if computed != package.computed_sha256 {
        return Err(SkillInstallError::Invalid(format!(
            "Swarm package hash mismatch: local {computed}, swarm {}",
            package.computed_sha256
        )));
    }
    if let Some(declared) = package.declared_sha256.as_deref()
        && !declared.eq_ignore_ascii_case(&computed)
    {
        return Err(SkillInstallError::Invalid(format!(
            "Declared package hash mismatch: declared {declared}, computed {computed}"
        )));
    }
    if let Some(expected) = expected_sha256
        && (!expected.eq_ignore_ascii_case(&package.computed_sha256)
            || !expected.eq_ignore_ascii_case(&computed))
    {
        return Err(SkillInstallError::Invalid(format!(
            "Skill changed since review: expected sha256 {expected}, got {}. Run op='show' to review the latest version and try again.",
            package.computed_sha256
        )));
    }

    let mut ws = workspace.write().await;
    let skill_key = format!("skills/{}/SKILL.md", package.name);
    let metadata_key = format!("skills/{}/dyson-skill.json", package.name);
    if ws.get(&skill_key).is_some() && !force {
        return Err(SkillInstallError::AlreadyInstalled {
            current_version: installed_skill_version(ws.get(&metadata_key).as_deref()),
        });
    }
    ws.set(&skill_key, &package.skill_md);
    let version = package.version.clone();
    // The description goes into the system prompt, so take it from the text
    // the digest covers.  A published agent skill without one there gets none;
    // the catalogue's was not part of what was reviewed.
    let mut description = crate::skill::local::description_of(&package.skill_md);
    if description.is_empty() && !is_agent_marketplace(marketplace) {
        description = package.description;
    }
    let metadata = json!({
        "schema_version": 1,
        "name": package.name,
        "version": version,
        "description": description,
        "origin": {
            "kind": "marketplace",
            "marketplace_id": package.marketplace_id,
            "marketplace_name": package.marketplace_name,
            "sha256": computed,
        },
        "installed_at": now_rfc3339ish(),
    });
    let metadata = serde_json::to_string_pretty(&metadata).unwrap_or_else(|_| "{}".into());
    ws.set(&metadata_key, &format!("{metadata}\n"));
    ws.save()?;
    ws.journal(&format!(
        "Installed marketplace skill '{}' from '{}'.",
        skill, marketplace
    ));
    ws.save()?;
    Ok(SkillInstallOutcome {
        installed: true,
        version,
        sha256: computed,
    })
}

fn installed_skill_version(metadata: Option<&str>) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(metadata?).ok()?;
    value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn remove_skill(ctx: &ToolContext, skill: &str) -> dyson_core::error::Result<ToolOutput> {
    if skill.is_empty() {
        return Ok(ToolOutput::error("'skill' is required for remove"));
    }
    let ws = ctx.workspace("skill_marketplace")?;
    match remove_skill_from_workspace(ws, skill).await {
        Ok(_) => Ok(ToolOutput::success(format!(
            "Removed skill '{skill}' from skills/{skill}/SKILL.md."
        ))),
        Err(SkillRemoveError::Invalid(msg)) => Ok(ToolOutput::error(msg)),
        Err(SkillRemoveError::NotInstalled) => Ok(ToolOutput::error(format!(
            "Skill '{skill}' is not installed."
        ))),
        Err(SkillRemoveError::Workspace(err)) => Err(err),
    }
}

pub async fn remove_skill_from_workspace(
    workspace: &crate::workspace::WorkspaceHandle,
    skill: &str,
) -> Result<SkillRemoveOutcome, SkillRemoveError> {
    if !is_valid_skill_name(skill) {
        return Err(SkillRemoveError::Invalid(format!(
            "Invalid skill name '{skill}'"
        )));
    }
    let mut ws = workspace.write().await;
    let skill_key = format!("skills/{skill}/SKILL.md");
    let metadata_key = format!("skills/{skill}/dyson-skill.json");
    let removed_body = ws.remove(&skill_key)?;
    let removed_metadata = ws.remove(&metadata_key)?;
    if !removed_body && !removed_metadata {
        return Err(SkillRemoveError::NotInstalled);
    }
    ws.journal(&format!("Removed skill '{skill}'."));
    ws.save()?;
    Ok(SkillRemoveOutcome {
        uninstalled: true,
        skill: skill.to_owned(),
    })
}

async fn swarm_get<T: for<'de> Deserialize<'de>>(path: &str) -> dyson_core::error::Result<T> {
    let cfg = crate::swarm_state_sync::config_snapshot().ok_or_else(|| {
        dyson_core::error::DysonError::tool(
            "skill_marketplace",
            "Swarm state sync is not configured; marketplace catalog is unavailable",
        )
    })?;
    let base = marketplace_base_from_state_url(&cfg.url).map_err(|e| {
        dyson_core::error::DysonError::tool(
            "skill_marketplace",
            format!("bad Swarm state sync URL: {e}"),
        )
    })?;
    let url = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let resp = crate::http::client()
        .get(&url)
        .bearer_auth(&cfg.token)
        .send()
        .await
        .map_err(|e| dyson_core::error::DysonError::tool("skill_marketplace", e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| dyson_core::error::DysonError::tool("skill_marketplace", e.to_string()))?;
    if !status.is_success() {
        return Err(dyson_core::error::DysonError::tool(
            "skill_marketplace",
            format!("Swarm marketplace request failed ({status}): {text}"),
        ));
    }
    serde_json::from_str(&text).map_err(|e| {
        dyson_core::error::DysonError::tool("skill_marketplace", format!("parse response: {e}"))
    })
}

fn marketplace_base_from_state_url(url: &str) -> Result<String, String> {
    use dyson_common::contracts::SWARM_INTERNAL_STATE_FILE_PATH;
    if let Some(prefix) = url.strip_suffix(SWARM_INTERNAL_STATE_FILE_PATH) {
        return Ok(format!("{prefix}/v1/internal"));
    }
    if let Some(prefix) = url.strip_suffix("/state/file") {
        return Ok(prefix.to_string());
    }
    Err(format!(
        "expected URL ending in {SWARM_INTERNAL_STATE_FILE_PATH}"
    ))
}

const AGENT_MARKETPLACE_PREFIX: &str = "agent-";

fn is_agent_marketplace(marketplace: &str) -> bool {
    marketplace
        .strip_prefix(AGENT_MARKETPLACE_PREFIX)
        .is_some_and(|id| !id.is_empty())
}

fn normalize_expected_sha256<'a>(
    marketplace: &str,
    expected: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    let expected = expected.map(str::trim).filter(|value| !value.is_empty());
    let Some(expected) = expected else {
        if is_agent_marketplace(marketplace) {
            return Err(
                "`sha256` from op='show' is required when installing or updating a published agent skill"
                    .into(),
            );
        }
        return Ok(None);
    };
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("`sha256` must be a 64-character hex SHA-256 digest".into());
    }
    Ok(Some(expected))
}

fn skill_content_path(marketplace: &str, skill: &str, expected_sha256: Option<&str>) -> String {
    let base = format!(
        "skill-marketplaces/{}/skills/{}/content",
        url_component(marketplace),
        url_component(skill)
    );
    match expected_sha256 {
        Some(sha256) => format!("{base}?sha256={}", sha256.to_ascii_lowercase()),
        None => base,
    }
}

fn url_component(value: &str) -> String {
    value.replace('/', "%2F")
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    out
}

fn hex_digit(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'a' + (n - 10)) as char,
    }
}

fn now_rfc3339ish() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_marketplace_base_from_state_url() {
        assert_eq!(
            marketplace_base_from_state_url("https://swarm.test/v1/internal/state/file").unwrap(),
            "https://swarm.test/v1/internal"
        );
    }

    #[test]
    fn validates_skill_names() {
        assert!(is_valid_skill_name("code-review"));
        assert!(!is_valid_skill_name("../bad"));
        assert!(!is_valid_skill_name("-bad"));
        assert!(!is_valid_skill_name("bad-"));
    }

    #[tokio::test]
    async fn installs_package_and_metadata() {
        let skill_md = "---\nname: code-review\ndescription: Review code.\n---\n\nRead the diff.";
        let computed_sha256 = sha256_hex(skill_md.as_bytes());
        let package = SkillPackageBody {
            marketplace_id: "official".into(),
            marketplace_name: "Official Skills".into(),
            name: "code-review".into(),
            version: "1.0.0".into(),
            description: "Review code.".into(),
            declared_sha256: Some(computed_sha256.clone()),
            computed_sha256: computed_sha256.clone(),
            skill_md: skill_md.into(),
        };
        let ws = crate::workspace::InMemoryWorkspace::new();
        let ctx = ToolContext::for_test_with_workspace(ws);

        let workspace = ctx.workspace("test").unwrap().clone();
        let out = install_skill_package_to_workspace(
            &workspace,
            "official",
            "code-review",
            package,
            false,
        )
        .await
        .unwrap();
        assert!(out.installed);
        assert_eq!(out.version, "1.0.0");
        assert_eq!(out.sha256, computed_sha256);

        let ws = ctx.workspace.unwrap();
        let ws = ws.read().await;
        assert_eq!(ws.get("skills/code-review/SKILL.md").unwrap(), skill_md);
        let metadata: serde_json::Value =
            serde_json::from_str(&ws.get("skills/code-review/dyson-skill.json").unwrap()).unwrap();
        assert_eq!(metadata["name"], "code-review");
        assert_eq!(metadata["version"], "1.0.0");
        assert_eq!(metadata["description"], "Review code.");
        assert_eq!(metadata["origin"]["kind"], "marketplace");
        assert_eq!(metadata["origin"]["marketplace_id"], "official");
        assert_eq!(metadata["origin"]["marketplace_name"], "Official Skills");
        assert_eq!(metadata["origin"]["sha256"], computed_sha256);
    }

    #[test]
    fn the_digest_is_shown_only_with_the_end_of_the_text() {
        let body = "\u{20ac}".repeat(SHOW_PAGE_BYTES / 2) + "hidden tail";
        let sha256 = sha256_hex(body.as_bytes());
        let mut seen = 0;
        let mut offset = 0;
        let last = loop {
            let page = review_page(&body, offset, &sha256[..12]).unwrap();
            seen += 1;
            let Some((_, next)) = page.split_once("offset=") else {
                break page;
            };
            assert!(!page.contains(&sha256) && !page.contains("hidden tail"));
            assert!(page.contains(&sha256[..12]));
            offset = next.split(',').next().unwrap().parse().unwrap();
        };
        assert_eq!(seen, 2);
        assert!(last.contains("hidden tail") && last.contains(&sha256));

        // Pages of two versions cannot be mixed, and a bad offset is no panic.
        assert!(review_page(&body, offset, "").is_err());
        assert!(review_page("other", 1, &sha256[..12]).is_err());
        assert!(review_page(&body, 1, &sha256[..12]).is_err());
        assert!(review_page(&body, u64::MAX, &sha256[..12]).is_err());
        assert!(review_page("short", 0, "").unwrap().contains("sha256: "));
    }

    #[tokio::test]
    async fn an_agent_skills_description_comes_from_the_reviewed_text() {
        for (skill_md, expected) in [
            (
                "---\nname: x\ndescription: Reviewed.\n---\n\nBody.",
                "Reviewed.",
            ),
            ("---\nname: x\n---\n\nBody.", ""),
        ] {
            let sha256 = sha256_hex(skill_md.as_bytes());
            let package = SkillPackageBody {
                marketplace_id: "agent-1".into(),
                marketplace_name: "Agent".into(),
                name: "x".into(),
                version: "1".into(),
                description: "Never reviewed.".into(),
                declared_sha256: None,
                computed_sha256: sha256.clone(),
                skill_md: skill_md.into(),
            };
            let ctx =
                ToolContext::for_test_with_workspace(crate::workspace::InMemoryWorkspace::new());
            let workspace = ctx.workspace("test").unwrap().clone();
            install_skill_package_to_workspace_pinned(
                &workspace,
                "agent-1",
                "x",
                package,
                false,
                Some(&sha256),
            )
            .await
            .unwrap();
            let metadata = workspace
                .read()
                .await
                .get("skills/x/dyson-skill.json")
                .unwrap();
            let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
            assert_eq!(metadata["description"], expected);
        }
    }

    #[tokio::test]
    async fn rejects_mismatched_marketplace_response() {
        let skill_md = "body";
        let package = SkillPackageBody {
            marketplace_id: "other".into(),
            marketplace_name: "Other".into(),
            name: "code-review".into(),
            version: "1.0.0".into(),
            description: "Review code.".into(),
            declared_sha256: None,
            computed_sha256: sha256_hex(skill_md.as_bytes()),
            skill_md: skill_md.into(),
        };
        let ws = crate::workspace::InMemoryWorkspace::new();
        let ctx = ToolContext::for_test_with_workspace(ws);

        let workspace = ctx.workspace("test").unwrap().clone();
        let out = install_skill_package_to_workspace(
            &workspace,
            "official",
            "code-review",
            package,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(out, SkillInstallError::Invalid(msg) if msg.contains("Marketplace response id mismatch"))
        );
    }

    #[tokio::test]
    async fn removes_installed_skill_files() {
        let ws = crate::workspace::InMemoryWorkspace::new()
            .with_file("skills/code-review/SKILL.md", "body")
            .with_file("skills/code-review/dyson-skill.json", "{}");
        let ctx = ToolContext::for_test_with_workspace(ws);

        let out = remove_skill(&ctx, "code-review").await.unwrap();
        assert!(!out.is_error, "{}", out.content);

        let ws = ctx.workspace.unwrap();
        let ws = ws.read().await;
        assert!(ws.get("skills/code-review/SKILL.md").is_none());
        assert!(ws.get("skills/code-review/dyson-skill.json").is_none());
    }

    #[tokio::test]
    async fn remove_workspace_helper_reports_missing_skill() {
        let ws = crate::workspace::InMemoryWorkspace::new();
        let ctx = ToolContext::for_test_with_workspace(ws);
        let workspace = ctx.workspace("test").unwrap().clone();

        let out = remove_skill_from_workspace(&workspace, "code-review")
            .await
            .unwrap_err();
        assert!(matches!(out, SkillRemoveError::NotInstalled));
    }

    #[test]
    fn expected_sha256_validation_matches_swarm_contract() {
        let valid = "a".repeat(64);
        assert!(
            normalize_expected_sha256("agent-box-1", None)
                .unwrap_err()
                .contains("sha256")
        );
        assert!(
            normalize_expected_sha256("agent-box-1", Some("   "))
                .unwrap_err()
                .contains("sha256")
        );
        assert!(
            normalize_expected_sha256("agent-box-1", Some("not-hex"))
                .unwrap_err()
                .contains("64-character hex")
        );
        assert_eq!(
            normalize_expected_sha256("agent-box-1", Some(&valid)).unwrap(),
            Some(valid.as_str())
        );
        assert_eq!(
            normalize_expected_sha256("team-skills", None).unwrap(),
            None
        );
        assert!(
            normalize_expected_sha256("team-skills", Some("deadbeef"))
                .unwrap_err()
                .contains("64-character hex")
        );
        assert_eq!(
            normalize_expected_sha256("team-skills", Some(&valid.to_uppercase())).unwrap(),
            Some(valid.to_uppercase().as_str())
        );
    }

    #[test]
    fn content_path_appends_lowercase_sha256_query_when_pinned() {
        let upper = "A".repeat(64);
        let lower = "a".repeat(64);
        assert_eq!(
            skill_content_path("team-skills", "code-review", None),
            "skill-marketplaces/team-skills/skills/code-review/content"
        );
        assert_eq!(
            skill_content_path("agent-box-1", "code-review", Some(&upper)),
            format!("skill-marketplaces/agent-box-1/skills/code-review/content?sha256={lower}")
        );
    }

    #[tokio::test]
    async fn pinned_install_rejects_changed_sha256_before_writing_skill_md() {
        let skill_md = "---\nname: code-review\ndescription: Review code.\n---\n\nNew body.";
        let computed_sha256 = sha256_hex(skill_md.as_bytes());
        let stale_sha256 = "0".repeat(64);
        assert_ne!(computed_sha256, stale_sha256);
        let package = SkillPackageBody {
            marketplace_id: "agent-box-1".into(),
            marketplace_name: "Box 1 skills".into(),
            name: "code-review".into(),
            version: "0.1.0".into(),
            description: "Review code.".into(),
            declared_sha256: Some(computed_sha256.clone()),
            computed_sha256: computed_sha256.clone(),
            skill_md: skill_md.into(),
        };
        let ws = crate::workspace::InMemoryWorkspace::new();
        let ctx = ToolContext::for_test_with_workspace(ws);
        let workspace = ctx.workspace("test").unwrap().clone();

        let err = install_skill_package_to_workspace_pinned(
            &workspace,
            "agent-box-1",
            "code-review",
            package.clone(),
            false,
            Some(&stale_sha256),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, SkillInstallError::Invalid(msg) if msg.contains("Skill changed since review"))
        );

        {
            let ws = workspace.read().await;
            assert!(ws.get("skills/code-review/SKILL.md").is_none());
            assert!(ws.get("skills/code-review/dyson-skill.json").is_none());
        }

        // Installing with the matching digest (case-insensitive) succeeds.
        let upper = computed_sha256.to_uppercase();
        let out = install_skill_package_to_workspace_pinned(
            &workspace,
            "agent-box-1",
            "code-review",
            package,
            false,
            Some(&upper),
        )
        .await
        .unwrap();
        assert!(out.installed);
        assert_eq!(out.sha256, computed_sha256);
        let ws = workspace.read().await;
        assert_eq!(ws.get("skills/code-review/SKILL.md").unwrap(), skill_md);
    }

    #[tokio::test]
    async fn tool_install_and_update_require_sha256_for_agent_marketplaces() {
        let tool = SkillMarketplaceTool;
        assert!(tool.input_schema()["properties"]["sha256"].is_object());

        let ws = crate::workspace::InMemoryWorkspace::new();
        let ctx = ToolContext::for_test_with_workspace(ws);
        for op in ["install", "update"] {
            let out = tool
                .run(
                    &json!({
                        "op": op,
                        "marketplace": "agent-box-1",
                        "skill": "debug-logs"
                    }),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(out.is_error, "expected error for {op} without sha256");
            assert!(out.content.contains("sha256"), "{}", out.content);
        }

        let bad = tool
            .run(
                &json!({
                    "op": "install",
                    "marketplace": "team-skills",
                    "skill": "code-review",
                    "sha256": "too-short"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bad.is_error);
        assert!(bad.content.contains("64-character hex"), "{}", bad.content);
    }
}
