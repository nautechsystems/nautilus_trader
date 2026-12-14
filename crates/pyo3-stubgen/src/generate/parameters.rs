use std::{
    collections::{BTreeSet, HashSet},
    fmt,
};

use pyo3_stub_gen::{ImportRef, ModuleRef};

use super::qualifier::qualified_for_module;
use crate::{
    TypeInfo,
    generate::{Import, escape_keyword},
    type_info::{ParameterDefault as ParameterDefaultInfo, ParameterInfo, ParameterKind},
};

/// Default value of a parameter (runtime version)
#[derive(Clone, Debug, PartialEq)]
pub enum ParameterDefault {
    /// No default value
    None,
    /// Default value expression with optional module qualification info
    Expr {
        /// The default value expression (without module prefix)
        value: String,
        /// Source module of the type referenced in the default value
        source_module: Option<ModuleRef>,
    },
}

/// A single parameter in a Python function/method signature
///
/// This struct represents a parameter at runtime during stub generation.
#[derive(Clone, Debug, PartialEq)]
pub struct Parameter {
    /// Parameter name
    pub name: &'static str,
    /// Parameter kind (positional-only, keyword-only, etc.)
    pub kind: ParameterKind,
    /// Type information
    pub type_info: TypeInfo,
    /// Default value
    pub default: ParameterDefault,
}

impl Import for Parameter {
    fn import(&self) -> HashSet<ImportRef> {
        self.type_info.import.clone()
    }
}

impl From<&ParameterInfo> for Parameter {
    fn from(info: &ParameterInfo) -> Self {
        Self {
            name: info.name,
            kind: info.kind,
            type_info: (info.type_info)(),
            default: match &info.default {
                ParameterDefaultInfo::None => ParameterDefault::None,
                ParameterDefaultInfo::Expr {
                    value,
                    source_module,
                } => ParameterDefault::Expr {
                    value: value(),
                    source_module: source_module.and_then(|f| f()),
                },
            },
        }
    }
}

impl fmt::Display for Parameter {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let name = escape_keyword(self.name);
        match self.kind {
            ParameterKind::VarPositional => {
                write!(f, "*{name}: {}", self.type_info)
            }
            ParameterKind::VarKeyword => {
                write!(f, "**{name}: {}", self.type_info)
            }
            _ => {
                write!(f, "{name}: {}", self.type_info)?;

                match &self.default {
                    ParameterDefault::None => Ok(()),
                    ParameterDefault::Expr { value, .. } => write!(f, " = {}", value),
                }
            }
        }
    }
}

/// Container for parameters in a Python function/method signature
///
/// This struct organizes parameters into sections according to Python's signature syntax,
/// ensuring proper ordering and placement of delimiters (`/` and `*`).
#[derive(Clone, Debug, PartialEq)]
pub struct Parameters {
    /// Positional-only parameters (before `/`)
    pub positional_only: Vec<Parameter>,
    /// Positional or keyword parameters
    pub positional_or_keyword: Vec<Parameter>,
    /// Keyword-only parameters (after `*`)
    pub keyword_only: Vec<Parameter>,
    /// Variable positional parameter (`*args`)
    pub varargs: Option<Parameter>,
    /// Variable keyword parameter (`**kwargs`)
    pub varkw: Option<Parameter>,
}

impl Parameters {
    /// Create an empty Parameters container
    pub fn new() -> Self {
        Self {
            positional_only: Vec::new(),
            positional_or_keyword: Vec::new(),
            keyword_only: Vec::new(),
            varargs: None,
            varkw: None,
        }
    }

    /// Build Parameters from a slice of ParameterInfo
    pub fn from_infos(infos: &[ParameterInfo]) -> Self {
        let mut params = Self::new();

        for info in infos {
            let param = Parameter::from(info);
            match param.kind {
                ParameterKind::PositionalOnly => params.positional_only.push(param),
                ParameterKind::PositionalOrKeyword => params.positional_or_keyword.push(param),
                ParameterKind::KeywordOnly => params.keyword_only.push(param),
                ParameterKind::VarPositional => params.varargs = Some(param),
                ParameterKind::VarKeyword => params.varkw = Some(param),
            }
        }

        params
    }

    /// Iterate over all parameters in signature order
    pub fn iter_entries(&self) -> impl Iterator<Item = &Parameter> {
        self.positional_only
            .iter()
            .chain(self.positional_or_keyword.iter())
            .chain(self.varargs.iter())
            .chain(self.keyword_only.iter())
            .chain(self.varkw.iter())
    }

    /// Check if there are no parameters at all
    pub fn is_empty(&self) -> bool {
        self.positional_only.is_empty()
            && self.positional_or_keyword.is_empty()
            && self.keyword_only.is_empty()
            && self.varargs.is_none()
            && self.varkw.is_none()
    }
}

impl Default for Parameters {
    fn default() -> Self {
        Self::new()
    }
}

impl Import for Parameters {
    fn import(&self) -> HashSet<ImportRef> {
        self.iter_entries().flat_map(|p| p.import()).collect()
    }
}

impl fmt::Display for Parameters {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut parts = Vec::new();

        // Positional-only parameters
        for param in &self.positional_only {
            parts.push(param.to_string());
        }

        // Insert `/` delimiter if there are positional-only parameters
        if !self.positional_only.is_empty() {
            parts.push("/".to_string());
        }

        // Positional or keyword parameters
        for param in &self.positional_or_keyword {
            parts.push(param.to_string());
        }

        // Variable positional parameter or bare `*` for keyword-only
        if let Some(varargs) = &self.varargs {
            parts.push(varargs.to_string());
        } else if !self.keyword_only.is_empty() {
            // Need bare `*` to indicate keyword-only parameters follow
            parts.push("*".to_string());
        }

        // Keyword-only parameters
        for param in &self.keyword_only {
            parts.push(param.to_string());
        }

        // Variable keyword parameter
        if let Some(varkw) = &self.varkw {
            parts.push(varkw.to_string());
        }

        write!(f, "{}", parts.join(", "))
    }
}

impl Parameters {
    /// Format parameters with module-qualified type names
    ///
    /// This method uses the target module context to qualify type identifiers
    /// within compound type expressions based on their source modules.
    pub fn fmt_for_module(&self, target_module: &str) -> String {
        self.fmt_for_scope(target_module, &BTreeSet::new())
    }

    pub(super) fn fmt_for_scope(
        &self,
        target_module: &str,
        pending_classes: &BTreeSet<&str>,
    ) -> String {
        let mut parts = Vec::new();

        // Positional-only parameters
        for param in &self.positional_only {
            parts.push(Self::format_param(param, target_module, pending_classes));
        }

        // Insert `/` delimiter if there are positional-only parameters
        if !self.positional_only.is_empty() {
            parts.push("/".to_string());
        }

        // Positional or keyword parameters
        for param in &self.positional_or_keyword {
            parts.push(Self::format_param(param, target_module, pending_classes));
        }

        // Variable positional parameter or bare `*` for keyword-only
        if let Some(varargs) = &self.varargs {
            parts.push(Self::format_param(varargs, target_module, pending_classes));
        } else if !self.keyword_only.is_empty() {
            // Need bare `*` to indicate keyword-only parameters follow
            parts.push("*".to_string());
        }

        // Keyword-only parameters
        for param in &self.keyword_only {
            parts.push(Self::format_param(param, target_module, pending_classes));
        }

        // Variable keyword parameter
        if let Some(varkw) = &self.varkw {
            parts.push(Self::format_param(varkw, target_module, pending_classes));
        }

        parts.join(", ")
    }

    /// Format a single parameter with qualified type names
    fn format_param(
        param: &Parameter,
        target_module: &str,
        pending_classes: &BTreeSet<&str>,
    ) -> String {
        let qualified_type = qualified_for_module(&param.type_info, target_module);
        let name = escape_keyword(param.name);
        match param.kind {
            ParameterKind::VarPositional => format!("*{name}: {qualified_type}"),
            ParameterKind::VarKeyword => format!("**{name}: {qualified_type}"),
            _ => {
                let base = format!("{name}: {qualified_type}");
                match &param.default {
                    ParameterDefault::None => base,
                    ParameterDefault::Expr {
                        value,
                        source_module,
                    } => {
                        let qualified_expr =
                            qualify_default_value(value, source_module.as_ref(), target_module);

                        let expression = match qualified_expr.split_once('.') {
                            Some((name, _)) if pending_classes.contains(name) => "...",
                            _ => &qualified_expr,
                        };

                        format!("{base} = {expression}")
                    }
                }
            }
        }
    }
}

/// Qualify a default value expression based on target module
///
/// This function adds module prefixes to default value expressions
/// when the source module differs from the target module.
fn qualify_default_value(
    value: &str,
    source_module: Option<&ModuleRef>,
    target_module: &str,
) -> String {
    if value == "..." {
        return value.to_string();
    }

    let Some(module_ref) = source_module else {
        return value.to_string();
    };

    let Some(module_name) = module_ref.get() else {
        return value.to_string();
    };

    // Check if same module using exact match only
    // This avoids incorrectly treating pkg.a._core and pkg.b._core as the same module
    if module_name == target_module {
        value.to_string()
    } else {
        // Use the last component of the module path for qualification
        // This matches how imports are typically structured (e.g., `from pkg import _core`)
        let module_component = module_name.rsplit('.').next().unwrap_or(module_name);
        format!("{}.{}", module_component, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_positional_only() {
        let params = Parameters {
            positional_only: vec![
                Parameter {
                    name: "x",
                    kind: ParameterKind::PositionalOnly,
                    type_info: TypeInfo::builtin("int"),
                    default: ParameterDefault::None,
                },
                Parameter {
                    name: "y",
                    kind: ParameterKind::PositionalOnly,
                    type_info: TypeInfo::builtin("int"),
                    default: ParameterDefault::None,
                },
            ],
            ..Default::default()
        };

        assert_eq!(params.to_string(), "x: int, y: int, /");
    }

    #[test]
    fn test_keyword_only() {
        let params = Parameters {
            keyword_only: vec![Parameter {
                name: "kw",
                kind: ParameterKind::KeywordOnly,
                type_info: TypeInfo::builtin("str"),
                default: ParameterDefault::Expr {
                    value: "None".to_string(),
                    source_module: None,
                },
            }],
            ..Default::default()
        };

        assert_eq!(params.to_string(), "*, kw: str = None");
    }

    #[test]
    fn test_mixed_with_defaults() {
        let params = Parameters {
            positional_only: vec![Parameter {
                name: "token",
                kind: ParameterKind::PositionalOnly,
                type_info: TypeInfo::builtin("str"),
                default: ParameterDefault::None,
            }],
            keyword_only: vec![
                Parameter {
                    name: "retries",
                    kind: ParameterKind::KeywordOnly,
                    type_info: TypeInfo::builtin("int"),
                    default: ParameterDefault::Expr {
                        value: "3".to_string(),
                        source_module: None,
                    },
                },
                Parameter {
                    name: "timeout",
                    kind: ParameterKind::KeywordOnly,
                    type_info: TypeInfo::builtin("float"),
                    default: ParameterDefault::None,
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            params.to_string(),
            "token: str, /, *, retries: int = 3, timeout: float"
        );
    }

    #[test]
    fn test_varargs_kwargs() {
        let params = Parameters {
            varargs: Some(Parameter {
                name: "args",
                kind: ParameterKind::VarPositional,
                type_info: TypeInfo::builtin("str"),
                default: ParameterDefault::None,
            }),
            varkw: Some(Parameter {
                name: "kwargs",
                kind: ParameterKind::VarKeyword,
                type_info: TypeInfo::any(),
                default: ParameterDefault::None,
            }),
            ..Default::default()
        };

        assert_eq!(params.to_string(), "*args: str, **kwargs: typing.Any");
    }

    #[test]
    fn test_qualify_default_value_same_module() {
        // Same module: no qualification needed
        let module_ref = ModuleRef::Named("pkg._core".to_string());
        let result = qualify_default_value("C.C1", Some(&module_ref), "pkg._core");
        assert_eq!(result, "C.C1");
    }

    #[test]
    fn test_qualify_default_value_different_module() {
        // Different module: add qualification
        let module_ref = ModuleRef::Named("pkg._core".to_string());
        let result = qualify_default_value("C.C1", Some(&module_ref), "pkg");
        assert_eq!(result, "_core.C.C1");
    }

    #[test]
    fn test_qualify_default_value_different_submodules() {
        // P2 fix: pkg.a._core and pkg.b._core should be treated as different modules
        // (previously suffix matching would incorrectly treat them as same)
        let module_ref = ModuleRef::Named("pkg.a._core".to_string());
        let result = qualify_default_value("C.C1", Some(&module_ref), "pkg.b._core");
        assert_eq!(result, "_core.C.C1");
    }

    #[test]
    fn test_qualify_default_value_no_source_module() {
        // No source module: return value unchanged
        let result = qualify_default_value("None", None, "pkg._core");
        assert_eq!(result, "None");
    }
}
