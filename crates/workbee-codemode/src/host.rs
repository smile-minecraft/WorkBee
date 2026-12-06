//! Async host tool callback trait injected into the Code Mode sandbox.
//!
//! `workbee-codemode` never reads files or spawns OS commands directly; callers
//! (Broker / Agent Loop in production, mock implementations in tests) supply a
//! [`HostTools`] implementation, while `workbee-codemode` enforces [`PolicyEngine`]
//! checks before every host invocation.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use workbee_core::{PolicyEngine, PolicyProfile};

use crate::error::CodeModeError;

/// Boxed `Send` future returned by [`HostTools`] methods.
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, CodeModeError>> + Send + 'a>>;

/// Arguments for `tools.readFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileRequest {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Arguments for `tools.searchText`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchTextRequest {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// Arguments for `tools.listFiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListFilesRequest {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// Arguments for `tools.readSkill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSkillRequest {
    pub name: String,
}

/// Arguments for `tools.readSpill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSpillRequest {
    pub id: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Arguments for `tools.applyPatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyPatchRequest {
    pub path: String,
    pub patch: String,
}

/// Arguments for `tools.editFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditFileRequest {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
    #[serde(default)]
    pub replace_all: bool,
}

/// Arguments for `tools.writeFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteFileRequest {
    pub path: String,
    pub content: String,
}

/// Arguments for `tools.deleteFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFileRequest {
    pub path: String,
}

/// Arguments for `tools.moveFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveFileRequest {
    pub from: String,
    pub to: String,
}

/// Arguments for `tools.runPreset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPresetRequest {
    pub preset: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Arguments for `tools.publishPr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishPrRequest {
    pub commit_message: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// Push target branch; defaults to the branch the session is bound to.
    #[serde(default)]
    pub branch_name: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
}

/// Host-provided async callbacks backing the `tools.*` namespace inside QuickJS.
///
/// All calls are first validated against [`PolicyEngine`] by `workbee-codemode` before
/// delegating to this trait.
pub trait HostTools: Send + Sync + std::fmt::Debug {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, Value>;
    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, Value>;
    fn list_files(&self, req: ListFilesRequest) -> HostFuture<'_, Value>;
    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, Value>;
    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, Value>;
    fn apply_patch(&self, req: ApplyPatchRequest) -> HostFuture<'_, Value>;
    fn edit_file(&self, req: EditFileRequest) -> HostFuture<'_, Value>;
    fn write_file(&self, _req: WriteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.writeFile".to_string(),
                message: "writeFile is not implemented by this host".to_string(),
            })
        })
    }
    fn delete_file(&self, _req: DeleteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.deleteFile".to_string(),
                message: "deleteFile is not implemented by this host".to_string(),
            })
        })
    }
    fn move_file(&self, _req: MoveFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.moveFile".to_string(),
                message: "moveFile is not implemented by this host".to_string(),
            })
        })
    }
    fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value>;
    fn publish_pr(&self, req: PublishPrRequest) -> HostFuture<'_, Value>;
}

/// Enforces the Rust host-layer [`PolicyEngine`] check before dispatching a built-in tool call.
pub(crate) fn enforce_builtin_policy(
    policy: &PolicyEngine,
    tool_name: &str,
    args: &Value,
) -> Result<(), CodeModeError> {
    match tool_name {
        "readFile" => {
            let req: ReadFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy
                .check_read(Path::new(&req.path))
                .map_err(|err| CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                })?;
            Ok(())
        }
        "searchText" => {
            let req: SearchTextRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "listFiles" => {
            let req: ListFilesRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "readSkill" => {
            let req: ReadSkillRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            let name = req.name.trim();
            if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: format!("invalid skill name '{}'", req.name),
                });
            }
            Ok(())
        }
        "readSpill" => {
            let req: ReadSpillRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            let id = req.id.trim();
            if id.is_empty()
                || id.contains('/')
                || id.contains('\\')
                || id.contains("..")
                || id.contains('\0')
            {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: format!("invalid spill id '{}'", req.id),
                });
            }
            Ok(())
        }
        "applyPatch" => {
            let req: ApplyPatchRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "editFile" => {
            let req: EditFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "writeFile" => {
            let req: WriteFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "deleteFile" => {
            let req: DeleteFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "moveFile" => {
            let req: MoveFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.from)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            policy
                .check_write(Path::new(&req.to))
                .map_err(|err| CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                })?;
            Ok(())
        }
        "runPreset" => {
            let req: RunPresetRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy
                .check_run_preset(&req.preset)
                .map_err(|_| CodeModeError::PresetNotAllowed {
                    preset: req.preset.clone(),
                    profile: policy.profile().as_str().to_string(),
                    allowed: policy.preset_allowlist().describe(),
                })?;
            Ok(())
        }
        "publishPr" => {
            if policy.profile() != PolicyProfile::Editor {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: "publishPr is only permitted under editor profile".to_string(),
                });
            }
            let req: PublishPrRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if req.commit_message.trim().is_empty() || req.title.trim().is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "commitMessage and title must not be empty".to_string(),
                });
            }
            Ok(())
        }
        _ => Err(CodeModeError::PolicyDenied {
            tool: format!("tools.{tool_name}"),
            reason: "unknown built-in tool".to_string(),
        }),
    }
}

/// Dispatches a validated built-in tool call to [`HostTools`].
pub(crate) async fn dispatch_builtin_tool(
    host_tools: &dyn HostTools,
    tool_name: &str,
    args: Value,
) -> Result<Value, CodeModeError> {
    match tool_name {
        "readFile" => {
            let req: ReadFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_file(req).await
        }
        "searchText" => {
            let req: SearchTextRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.search_text(req).await
        }
        "listFiles" => {
            let req: ListFilesRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.list_files(req).await
        }
        "readSkill" => {
            let req: ReadSkillRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_skill(req).await
        }
        "readSpill" => {
            let req: ReadSpillRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_spill(req).await
        }
        "applyPatch" => {
            let req: ApplyPatchRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.apply_patch(req).await
        }
        "editFile" => {
            let req: EditFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.edit_file(req).await
        }
        "writeFile" => {
            let req: WriteFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.write_file(req).await
        }
        "deleteFile" => {
            let req: DeleteFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.delete_file(req).await
        }
        "moveFile" => {
            let req: MoveFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.move_file(req).await
        }
        "runPreset" => {
            let req: RunPresetRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.run_preset(req).await
        }
        "publishPr" => {
            let req: PublishPrRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.publish_pr(req).await
        }
        _ => Err(CodeModeError::PolicyDenied {
            tool: format!("tools.{tool_name}"),
            reason: "unknown built-in tool".to_string(),
        }),
    }
}
