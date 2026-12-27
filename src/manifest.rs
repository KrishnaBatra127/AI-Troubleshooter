use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub schema_version: String,
    pub app_name: String,
    pub tools: Vec<ToolSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub tool_type: ToolType,
    pub description: String,
    pub risk_level: RiskLevel,
    pub requires_admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<UndoSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_sensor: Option<VerifySensorSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolType {
    ReadOnly,
    WriteAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    None,
    Low,
    Medium,
    High,
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RiskLevel::None => write!(f, "none"),
            RiskLevel::Low => write!(f, "low"),
            RiskLevel::Medium => write!(f, "medium"),
            RiskLevel::High => write!(f, "high"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct UndoSpec {
    pub strategy: UndoStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_target: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoStrategy {
    Command,
    BackupFile,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct VerifySensorSpec {
    pub tool_name: String,
    pub delay_seconds: u64,
}

#[derive(Debug)]
pub struct ManifestError(pub String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "manifest error: {}", self.0)
    }
}

impl std::error::Error for ManifestError {}

impl Manifest {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ManifestError> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path).map_err(|e| {
            ManifestError(format!("failed to read '{}': {}", path.display(), e))
        })?;
        let manifest: Manifest = serde_json::from_str(&raw).map_err(|e| {
            ManifestError(format!("failed to parse '{}': {}", path.display(), e))
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version.trim().is_empty() {
            return Err(ManifestError("schema_version must not be empty".into()));
        }
        if self.app_name.trim().is_empty() {
            return Err(ManifestError("app_name must not be empty".into()));
        }
        if self.tools.is_empty() {
            return Err(ManifestError("tools list must not be empty".into()));
        }

        let mut seen_names = HashSet::new();
        let mut by_name = HashMap::new();
        for tool in &self.tools {
            if tool.name.trim().is_empty() {
                return Err(ManifestError("tool name must not be empty".into()));
            }
            if !seen_names.insert(tool.name.as_str()) {
                return Err(ManifestError(format!(
                    "duplicate tool name '{}'",
                    tool.name
                )));
            }
            by_name.insert(tool.name.as_str(), tool);
        }

        for tool in &self.tools {
            match tool.tool_type {
                ToolType::ReadOnly => {
                    if tool.risk_level != RiskLevel::None {
                        return Err(ManifestError(format!(
                            "read_only tool '{}' must have risk_level 'none', got '{}'",
                            tool.name, tool.risk_level
                        )));
                    }
                    if tool.requires_admin {
                        return Err(ManifestError(format!(
                            "read_only tool '{}' must have requires_admin: false",
                            tool.name
                        )));
                    }
                }
                ToolType::WriteAction => {
                    if tool.risk_level == RiskLevel::None {
                        return Err(ManifestError(format!(
                            "write_action tool '{}' must have risk_level in [low, medium, high], got 'none'",
                            tool.name
                        )));
                    }

                    let undo = tool.undo.as_ref().ok_or_else(|| {
                        ManifestError(format!(
                            "write_action tool '{}' must define an 'undo' block",
                            tool.name
                        ))
                    })?;

                    match undo.strategy {
                        UndoStrategy::Command => {
                            let target = undo
                                .tool_name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    ManifestError(format!(
                                        "write_action tool '{}' uses undo strategy 'command' and must specify 'tool_name'",
                                        tool.name
                                    ))
                                })?;
                            if !by_name.contains_key(target) {
                                return Err(ManifestError(format!(
                                    "write_action tool '{}' undo tool_name '{}' does not exist in manifest",
                                    tool.name, target
                                )));
                            }
                        }
                        UndoStrategy::BackupFile => {
                            let target = undo
                                .backup_target
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    ManifestError(format!(
                                        "write_action tool '{}' uses undo strategy 'backup_file' and must specify 'backup_target'",
                                        tool.name
                                    ))
                                })?;
                            let _ = target;
                        }
                        UndoStrategy::None => {}
                    }

                    let verify = tool.verify_sensor.as_ref().ok_or_else(|| {
                        ManifestError(format!(
                            "write_action tool '{}' must define a 'verify_sensor' block",
                            tool.name
                        ))
                    })?;

                    let sensor_name = verify.tool_name.trim();
                    if sensor_name.is_empty() {
                        return Err(ManifestError(format!(
                            "write_action tool '{}' verify_sensor.tool_name must not be empty",
                            tool.name
                        )));
                    }
                    let sensor_tool = by_name.get(sensor_name).ok_or_else(|| {
                        ManifestError(format!(
                            "write_action tool '{}' verify_sensor tool_name '{}' does not exist in manifest",
                            tool.name, sensor_name
                        ))
                    })?;
                    if sensor_tool.tool_type != ToolType::ReadOnly {
                        return Err(ManifestError(format!(
                            "write_action tool '{}' verify_sensor '{}' must be a read_only tool",
                            tool.name, sensor_name
                        )));
                    }
                }
            }
        }

        Ok(())
    }

    pub fn get_tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn first_read_only_tool(&self) -> Option<&ToolSpec> {
        self.tools.iter().find(|t| t.tool_type == ToolType::ReadOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_manifest() -> Manifest {
        Manifest {
            schema_version: "1.0".into(),
            app_name: "Test App".into(),
            tools: vec![
                ToolSpec {
                    name: "read_sensor".into(),
                    tool_type: ToolType::ReadOnly,
                    description: "Reads state".into(),
                    risk_level: RiskLevel::None,
                    requires_admin: false,
                    input_schema: None,
                    undo: None,
                    verify_sensor: None,
                },
                ToolSpec {
                    name: "do_fix".into(),
                    tool_type: ToolType::WriteAction,
                    description: "Fixes state".into(),
                    risk_level: RiskLevel::Low,
                    requires_admin: true,
                    input_schema: None,
                    undo: Some(UndoSpec {
                        strategy: UndoStrategy::BackupFile,
                        tool_name: None,
                        backup_target: Some("C:\\ProgramData\\app\\config.json".into()),
                    }),
                    verify_sensor: Some(VerifySensorSpec {
                        tool_name: "read_sensor".into(),
                        delay_seconds: 1,
                    }),
                },
            ],
        }
    }

    #[test]
    fn accepts_valid_manifest() {
        assert!(valid_manifest().validate().is_ok());
    }

    #[test]
    fn rejects_read_only_with_admin() {
        let mut m = valid_manifest();
        m.tools[0].requires_admin = true;
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_read_only_with_nonzero_risk() {
        let mut m = valid_manifest();
        m.tools[0].risk_level = RiskLevel::Low;
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_write_action_with_none_risk() {
        let mut m = valid_manifest();
        m.tools[1].risk_level = RiskLevel::None;
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_write_action_without_undo() {
        let mut m = valid_manifest();
        m.tools[1].undo = None;
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_write_action_without_verify_sensor() {
        let mut m = valid_manifest();
        m.tools[1].verify_sensor = None;
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_command_undo_pointing_to_missing_tool() {
        let mut m = valid_manifest();
        m.tools[1].undo = Some(UndoSpec {
            strategy: UndoStrategy::Command,
            tool_name: Some("nonexistent".into()),
            backup_target: None,
        });
        assert!(m.validate().is_err());
    }
}
