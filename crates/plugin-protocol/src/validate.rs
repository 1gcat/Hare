//! 插件 Manifest 结构与语义校验（纯同步、OS 策略可配置，无文件系统 IO）。
//!
//! 为 `plugin-host`（宿主机加载校验）与 `hare-cli`（离线包校验）提供单一权威校验规则。

use std::collections::HashSet;
use std::sync::OnceLock;

use hare_plugin_api::{MatchRule, PluginMode};
use regex::{Regex, RegexBuilder};

use crate::manifest::{Manifest, PLUGIN_ID_RE, REQUIRED_PROVIDES_VALUES};
use crate::package::validate_relative_package_path;
use crate::{protocol_version_compatible, PROTOCOL_VERSION};

/// 插件 ID 最大字符长度上限（防 Windows MAX_PATH 路径溢出）。
pub const MAX_PLUGIN_ID_LEN: usize = 128;
/// `runtime.startupTimeout` 允许的最小值（秒）。
pub const MIN_STARTUP_TIMEOUT_SECS: u64 = 1;
/// `runtime.startupTimeout` 允许的最大值（秒）。
pub const MAX_STARTUP_TIMEOUT_SECS: u64 = 30;
/// `runtime.maxRestart` 允许的最大值上限。
pub const MAX_RESTART_LIMIT: u32 = 10;
/// 单插件允许声明的 `matchRules` 数量上限。
pub const MAX_MATCH_RULES: usize = 16;
/// `matchRules` 正则最大编译大小（1 MiB）。
pub const MAX_RULE_REGEX_SIZE: usize = 1 << 20;
/// `matchRules` `maxLength` 上限。
pub const MAX_MATCH_RULE_LENGTH: usize = 4096;
/// 允许的 `supportedOs` 平台标识列表。
pub const KNOWN_OS_VALUES: &[&str] = &["windows", "linux", "macos"];

/// Manifest 结构校验选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManifestValidationOptions {
    /// 是否强制要求 `plugin.supportedOs` 包含当前宿主操作系统。
    /// `true` 时跨平台声明输出为 `error`（宿主机加载/安装场景）；`false` 时输出为 `warning`（离线跨平台校验场景）。
    pub require_current_os: bool,
}

/// Manifest 结构校验结果摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestValidationReport {
    /// 阻断性结构或规范错误列表；非空表示清单非法。
    pub errors: Vec<String>,
    /// 非阻断性提示/告警列表（如跨平台 OS 声明、越界待钳位参数、inline 模式声明热键等）。
    pub warnings: Vec<String>,
}

impl ManifestValidationReport {
    /// 判断清单是否通过校验（无任何阻断性错误）。
    ///
    /// 参数：`&self` - 校验结果摘要。
    /// 返回：`errors` 为空返回 `true`，否则返回 `false`。
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// 校验插件 ID 是否符合非空、长度上限 `1..=128` 及反向域名正则 `PLUGIN_ID_RE`。
///
/// 参数：`id` - 待校验的插件唯一标识字符串。
/// 返回：合法返回 `Ok(())`；超长、为空或不符合反向域名规范返回错误说明 `Err(String)`。
pub fn validate_plugin_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_PLUGIN_ID_LEN {
        return Err(format!(
            "plugin id '{id}' length must be within 1..={MAX_PLUGIN_ID_LEN} (got {})",
            id.len()
        ));
    }
    static COMPILED_PLUGIN_ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = COMPILED_PLUGIN_ID_RE
        .get_or_init(|| Regex::new(PLUGIN_ID_RE).expect("PLUGIN_ID_RE 常量必须是合法正则"));
    if !re.is_match(id) {
        return Err(format!(
            "invalid plugin id '{id}': must match reverse domain"
        ));
    }
    Ok(())
}

/// 校验插件 `Manifest` 的全部静态结构、协议版本兼容性与词法路径安全，不访问文件系统。
///
/// 参数：`manifest` - 已反序列化的插件清单；`opts` - 校验行为选项（控制跨 OS 是否阻断）。
/// 返回：包含错误列表与告警列表的 [`ManifestValidationReport`]。
pub fn validate_manifest_structure(
    manifest: &Manifest,
    opts: ManifestValidationOptions,
) -> ManifestValidationReport {
    let mut report = ManifestValidationReport::default();

    // 1. plugin.id / plugin.name / plugin.version / plugin.protocolVersion
    if let Err(err) = validate_plugin_id(&manifest.plugin.id) {
        report.errors.push(err);
    }
    if manifest.plugin.name.trim().is_empty() {
        report
            .errors
            .push("plugin.name must not be empty".to_string());
    }
    if semver::Version::parse(&manifest.plugin.version).is_err() {
        report.errors.push(format!(
            "invalid plugin.version '{}': must be valid SemVer",
            manifest.plugin.version
        ));
    }
    if let Some(proto_ver) = manifest.plugin.protocol_version.as_deref() {
        if !protocol_version_compatible(proto_ver, PROTOCOL_VERSION) {
            report.errors.push(format!(
                "unsupported plugin.protocolVersion '{proto_ver}' (host protocol is '{PROTOCOL_VERSION}')"
            ));
        }
    }

    // 2. plugin.supportedOs
    if manifest.plugin.supported_os.is_empty() {
        report
            .errors
            .push("plugin.supportedOs must not be empty".to_string());
    } else {
        for os in &manifest.plugin.supported_os {
            if !KNOWN_OS_VALUES
                .iter()
                .any(|known| os.eq_ignore_ascii_case(known))
            {
                report.errors.push(format!(
                    "unknown OS identifier '{os}' in plugin.supportedOs"
                ));
            }
        }
        let current_os = std::env::consts::OS;
        if !manifest
            .plugin
            .supported_os
            .iter()
            .any(|os| os.eq_ignore_ascii_case(current_os))
        {
            let msg = format!(
                "plugin '{}' does not support current OS '{}' (supportedOs: {:?})",
                manifest.plugin.id, current_os, manifest.plugin.supported_os
            );
            if opts.require_current_os {
                report.errors.push(msg);
            } else {
                report.warnings.push(msg);
            }
        }
    }

    // 3. components.provides 与主 Plugin 必填项
    if manifest.components.provides.is_empty() {
        report
            .errors
            .push("components.provides must have at least one entry".to_string());
    } else {
        let mut seen_provides = HashSet::with_capacity(manifest.components.provides.len());
        for p in &manifest.components.provides {
            if !REQUIRED_PROVIDES_VALUES.contains(&p.as_str()) {
                report.errors.push(format!("unknown component type '{p}'"));
            } else if !seen_provides.insert(p.as_str()) {
                report.errors.push(format!(
                    "duplicate component type '{p}' in components.provides"
                ));
            }
        }
    }

    if manifest.components.provides.iter().any(|p| p == "plugin") {
        if manifest.plugin.mode.is_none() {
            report.errors.push(
                "plugin.mode is required when components.provides includes 'plugin'".to_string(),
            );
        }
        if manifest.plugin.trigger_keywords.is_none() {
            report.errors.push(
                "plugin.triggerKeywords is required when components.provides includes 'plugin'"
                    .to_string(),
            );
        }
        if manifest.plugin.priority.is_none() {
            report.errors.push(
                "plugin.priority is required when components.provides includes 'plugin'"
                    .to_string(),
            );
        }
    }

    if manifest.plugin.effective_mode() == PluginMode::Inline
        && manifest
            .plugin
            .hotkey
            .as_deref()
            .is_some_and(|hotkey| !hotkey.trim().is_empty())
    {
        report.warnings.push(
            "plugin.hotkey is declared for mode = inline; search-window hotkey only takes effect for mode = panel"
                .to_string(),
        );
    }

    // 4. permissions.allow 去重校验
    let mut seen_perms = HashSet::with_capacity(manifest.permissions.allow.len());
    for perm in &manifest.permissions.allow {
        if !seen_perms.insert(*perm) {
            report.errors.push(format!(
                "duplicate permission declaration in permissions.allow: {perm:?}"
            ));
        }
    }

    // 5. plugin.matchRules 数量、长度与正则安全边界校验
    validate_match_rules(&manifest.plugin.match_rules, &mut report.errors);

    // 6. runtime 配置边界告警与 command 相对路径词法安全
    if !(MIN_STARTUP_TIMEOUT_SECS..=MAX_STARTUP_TIMEOUT_SECS)
        .contains(&manifest.runtime.startup_timeout)
    {
        report.warnings.push(format!(
            "runtime.startupTimeout={} is outside recommended range {}..={}",
            manifest.runtime.startup_timeout, MIN_STARTUP_TIMEOUT_SECS, MAX_STARTUP_TIMEOUT_SECS
        ));
    }
    if manifest.runtime.max_restart > MAX_RESTART_LIMIT {
        report.warnings.push(format!(
            "runtime.maxRestart={} exceeds limit {}; host will clamp it at runtime",
            manifest.runtime.max_restart, MAX_RESTART_LIMIT
        ));
    }
    if let Err(err) = validate_relative_package_path(&manifest.runtime.command) {
        report
            .errors
            .push(format!("invalid runtime.command: {err}"));
    }

    // 7. [ui] 入口与 [icon] 相对路径词法安全校验
    if let Some(ui) = &manifest.ui {
        for (field, entry_opt) in [
            ("ui.panelEntry", &ui.panel_entry),
            ("ui.settingsEntry", &ui.settings_entry),
        ] {
            if let Some(raw_entry) = entry_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Err(err) = validate_relative_package_path(raw_entry) {
                    report.errors.push(format!("invalid {field}: {err}"));
                }
            }
        }
    }
    if let Some(icon) = &manifest.icon {
        if let Err(err) = validate_relative_package_path(&icon.path) {
            report.errors.push(format!("invalid icon.path: {err}"));
        }
    }

    report
}

/// 校验插件 `matchRules` 的数量、必填字段、长度边界及正则编译体积限制。
///
/// 参数：`rules` - 待校验的规则切片；`errors` - 发现违例时追加错误描述的输出集合。
/// 返回：无。
fn validate_match_rules(rules: &[MatchRule], errors: &mut Vec<String>) {
    if rules.len() > MAX_MATCH_RULES {
        errors.push(format!(
            "plugin.matchRules count {} exceeds limit {}",
            rules.len(),
            MAX_MATCH_RULES
        ));
    }
    for rule in rules {
        match rule {
            MatchRule::Regex {
                id,
                label,
                pattern,
                min_length,
                max_length,
                ..
            } => {
                if id.trim().is_empty() || label.trim().is_empty() {
                    errors.push("matchRules[regex] id and label must not be empty".to_string());
                }
                if *max_length > MAX_MATCH_RULE_LENGTH || *min_length > *max_length {
                    errors.push(format!(
                        "matchRules[{id}] invalid length bounds: min={min_length}, max={max_length}"
                    ));
                }
                if let Err(err) = RegexBuilder::new(pattern)
                    .size_limit(MAX_RULE_REGEX_SIZE)
                    .build()
                {
                    errors.push(format!("matchRules[{id}] regex compile failed: {err}"));
                }
            }
            MatchRule::Keyword {
                id,
                label,
                keywords,
                ..
            } => {
                if id.trim().is_empty() || label.trim().is_empty() || keywords.is_empty() {
                    errors.push(
                        "matchRules[keyword] id, label, and keywords must not be empty".to_string(),
                    );
                }
            }
            MatchRule::Over {
                id,
                label,
                min_length,
                max_length,
                exclude,
                ..
            } => {
                if id.trim().is_empty() || label.trim().is_empty() {
                    errors.push("matchRules[over] id and label must not be empty".to_string());
                }
                if *max_length > MAX_MATCH_RULE_LENGTH || *min_length > *max_length {
                    errors.push(format!(
                        "matchRules[{id}] invalid length bounds: min={min_length}, max={max_length}"
                    ));
                }
                if let Some(excl) = exclude {
                    if let Err(err) = RegexBuilder::new(excl)
                        .size_limit(MAX_RULE_REGEX_SIZE)
                        .build()
                    {
                        errors.push(format!(
                            "matchRules[{id}] exclude regex compile failed: {err}"
                        ));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Manifest, PluginPermission};
    use hare_plugin_api::{MatchRule, RefineMode};

    fn parse_manifest(toml_str: &str) -> Manifest {
        toml::from_str(toml_str).expect("测试清单 TOML 应能反序列化")
    }

    fn base_valid_manifest(extra_plugin: &str, extra_tail: &str) -> Manifest {
        let current_os = std::env::consts::OS;
        parse_manifest(&format!(
            r#"
[plugin]
id = "com.example.valid"
name = "Valid Plugin"
version = "1.0.0"
description = "desc"
author = "tester"
mode = "inline"
triggerKeywords = ["vp"]
supportedOs = ["{current_os}"]
priority = 100
{extra_plugin}

[runtime]
command = "./bin/plugin.exe"

[components]
provides = ["plugin"]
{extra_tail}
"#
        ))
    }

    #[test]
    fn manifest_validation_checks_protocol_version_major_compat_consistently() {
        // protocolVersion = "3.0"、"3.1"、"3.2" 兼容通过，省略亦通过；"2.0" 与 "4.0" 报错
        for ver in ["3.0", "3.1", "3.2"] {
            let m = base_valid_manifest(&format!(r#"protocolVersion = "{ver}""#), "");
            assert_eq!(m.plugin.protocol_version.as_deref(), Some(ver));
            let report = validate_manifest_structure(
                &m,
                ManifestValidationOptions {
                    require_current_os: true,
                },
            );
            assert!(
                report.errors.is_empty(),
                "protocolVersion={ver} 应兼容通过，实际报错: {:?}",
                report.errors
            );
        }
        let omitted = base_valid_manifest("", "");
        assert_eq!(omitted.plugin.protocol_version, None);
        assert!(validate_manifest_structure(
            &omitted,
            ManifestValidationOptions {
                require_current_os: true,
            },
        )
        .is_valid());

        for bad_ver in ["2.0", "4.0", "dev", ""] {
            let m = base_valid_manifest(&format!(r#"protocolVersion = "{bad_ver}""#), "");
            let report = validate_manifest_structure(
                &m,
                ManifestValidationOptions {
                    require_current_os: true,
                },
            );
            assert!(
                !report.errors.is_empty(),
                "protocolVersion={bad_ver} 应报错"
            );
        }

        // 重复 provides 报错
        let mut dup_provides = base_valid_manifest("", "");
        dup_provides.components.provides = vec!["plugin".into(), "plugin".into()];
        let report = validate_manifest_structure(
            &dup_provides,
            ManifestValidationOptions {
                require_current_os: true,
            },
        );
        assert!(!report.errors.is_empty(), "重复 provides 应报错");

        // 重复 permissions.allow 报错
        let mut dup_perms = base_valid_manifest("", "");
        dup_perms.permissions.allow = vec![PluginPermission::Shell, PluginPermission::Shell];
        let report = validate_manifest_structure(
            &dup_perms,
            ManifestValidationOptions {
                require_current_os: true,
            },
        );
        assert!(!report.errors.is_empty(), "重复 permissions.allow 应报错");

        // 空 plugin.name 报错
        let mut empty_name = base_valid_manifest("", "");
        empty_name.plugin.name = "   ".into();
        let report = validate_manifest_structure(
            &empty_name,
            ManifestValidationOptions {
                require_current_os: true,
            },
        );
        assert!(!report.errors.is_empty(), "空 plugin.name 应报错");

        // 超长 id 报错
        let mut long_id = base_valid_manifest("", "");
        long_id.plugin.id = format!("com.example.{}", "a".repeat(120));
        let report = validate_manifest_structure(
            &long_id,
            ManifestValidationOptions {
                require_current_os: true,
            },
        );
        assert!(!report.errors.is_empty(), "超长 id 应报错");

        // 越界 matchRules 报错（长度超 4096 / 数量超 16）
        let mut overlong_rule = base_valid_manifest("", "");
        overlong_rule.plugin.match_rules = vec![MatchRule::Over {
            id: "r1".into(),
            label: "Run".into(),
            description: None,
            min_length: 2,
            max_length: 5000,
            exclude: None,
            refine: RefineMode::None,
        }];
        assert!(
            !validate_manifest_structure(
                &overlong_rule,
                ManifestValidationOptions {
                    require_current_os: true
                }
            )
            .errors
            .is_empty(),
            "越界 maxLength matchRules 应报错"
        );

        let mut too_many_rules = base_valid_manifest("", "");
        too_many_rules.plugin.match_rules = (0..17)
            .map(|i| MatchRule::Keyword {
                id: format!("k{i}"),
                label: "K".into(),
                description: None,
                keywords: vec!["kw".into()],
                refine: RefineMode::None,
            })
            .collect();
        assert!(
            !validate_manifest_structure(
                &too_many_rules,
                ManifestValidationOptions {
                    require_current_os: true
                }
            )
            .errors
            .is_empty(),
            "超过 16 条 matchRules 应报错"
        );

        // require_current_os = false 时跨 OS 仅产出 warning，true 时产出 error
        let other_os = if std::env::consts::OS == "windows" {
            "linux"
        } else {
            "windows"
        };
        let mut cross_os = base_valid_manifest("", "");
        cross_os.plugin.supported_os = vec![other_os.into()];

        let offline_report = validate_manifest_structure(
            &cross_os,
            ManifestValidationOptions {
                require_current_os: false,
            },
        );
        assert!(
            offline_report.errors.is_empty(),
            "require_current_os=false 时跨 OS 不应报错: {:?}",
            offline_report.errors
        );
        assert!(
            !offline_report.warnings.is_empty(),
            "require_current_os=false 时跨 OS 应产出 warning"
        );

        let host_report = validate_manifest_structure(
            &cross_os,
            ManifestValidationOptions {
                require_current_os: true,
            },
        );
        assert!(
            !host_report.errors.is_empty(),
            "require_current_os=true 时跨 OS 应产出 error"
        );
    }
}
