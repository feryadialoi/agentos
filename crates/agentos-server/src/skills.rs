//! Read-only Skills surface (v0.11): discovery metadata and full skill
//! bodies from the server's configured skill roots, using the same
//! discovery the agent runtime and CLI use (`agentos-skills`, ADR 0028).
//! Metadata only — skill activation and permissions stay inside the
//! runtime; no secrets are involved.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};

use agentos_skills::{SkillError, SkillScan, load};

use crate::state::ServerState;

fn owned_roots(state: &ServerState) -> Vec<(agentos_skills::SkillSource, std::path::PathBuf)> {
    state
        .skill_roots
        .iter()
        .map(|(source, path)| {
            let source = match source.as_str() {
                "global" => agentos_skills::SkillSource::Global,
                _ => agentos_skills::SkillSource::Workspace,
            };
            (source, path.clone())
        })
        .collect()
}

fn borrow_roots(
    roots: &[(agentos_skills::SkillSource, std::path::PathBuf)],
) -> Vec<(agentos_skills::SkillSource, &std::path::Path)> {
    roots.iter().map(|(s, p)| (*s, p.as_path())).collect()
}

fn error_text(error: &SkillError) -> String {
    error.to_string()
}

/// The skills an agent turn can load right now, read fresh from the roots:
/// active (not shadowed) skills in precedence order plus the number of
/// invalid packages skipped.
pub(crate) async fn active_skills(
    state: Arc<ServerState>,
) -> (Vec<agentos_skills::SkillMetadata>, usize) {
    let scans = tokio::task::spawn_blocking(move || {
        let owned = owned_roots(&state);
        agentos_skills::discover_with_errors(&borrow_roots(&owned))
    })
    .await
    .unwrap_or_default();
    let mut skills = Vec::new();
    let mut invalid = 0;
    for scan in scans {
        match scan {
            SkillScan::Valid(metadata) if metadata.shadowed_by.is_none() => skills.push(metadata),
            SkillScan::Valid(_) => {}
            SkillScan::Invalid { .. } => invalid += 1,
        }
    }
    (skills, invalid)
}

/// `GET /api/v1/skills`: discovered skills in precedence order plus the
/// invalid candidates with their rejection reasons.
pub async fn list_skills(State(state): State<Arc<ServerState>>) -> Response {
    let scans = tokio::task::spawn_blocking(move || {
        let owned = owned_roots(&state);
        agentos_skills::discover_with_errors(&borrow_roots(&owned))
    })
    .await
    .unwrap_or_default();

    let mut skills = Vec::new();
    let mut invalid = Vec::new();
    for scan in scans {
        match scan {
            SkillScan::Valid(metadata) => skills.push(serde_json::json!({
                "name": metadata.name,
                "description": metadata.description,
                "source": metadata.source.as_str(),
                "license": metadata.license,
                "allowedTools": metadata.allowed_tools,
                "skillMdPath": metadata.skill_md.display().to_string(),
                "root": metadata.root().display().to_string(),
                "warnings": metadata.warnings,
                "shadowedBy": metadata.shadowed_by.map(|p| p.display().to_string()),
                "shadows": metadata
                    .shadows
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>(),
            })),
            SkillScan::Invalid {
                skill_md,
                source,
                error,
            } => invalid.push(serde_json::json!({
                "identity": skill_md
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                "path": skill_md.display().to_string(),
                "source": source.as_str(),
                "error": error_text(&error),
            })),
        }
    }

    Json(serde_json::json!({ "skills": skills, "invalid": invalid })).into_response()
}

/// `GET /api/v1/skills/{name}`: full metadata plus the SKILL.md body.
pub async fn skill_detail(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    let lookup = name.clone();
    let result = tokio::task::spawn_blocking(move || {
        let owned = owned_roots(&state);
        load(&borrow_roots(&owned), &lookup)
    })
    .await
    .map_err(|error| error.to_string());
    match result {
        Ok(Ok(Some(skill))) => Json(serde_json::json!({
            "name": skill.metadata.name,
            "description": skill.metadata.description,
            "source": skill.metadata.source.as_str(),
            "license": skill.metadata.license,
            "allowedTools": skill.metadata.allowed_tools,
            "skillMdPath": skill.metadata.skill_md.display().to_string(),
            "root": skill.root.display().to_string(),
            "warnings": skill.metadata.warnings,
            "shadowedBy": skill.metadata.shadowed_by.map(|p| p.display().to_string()),
            "shadows": skill
                .metadata
                .shadows
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            "body": skill.body,
        }))
        .into_response(),
        Ok(Ok(None)) => crate::api::ApiError::not_found("skill", &name).into_response(),
        Ok(Err(error)) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "error": error.to_string() })),
        )
            .into_response(),
        Err(message) => crate::api::ApiError::internal(message).into_response(),
    }
}
