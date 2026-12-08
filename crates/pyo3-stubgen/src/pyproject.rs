//! Reads package metadata and stub generation settings from `pyproject.toml`.

use std::{fs, path::*};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PyProject {
    pub project: Project,
    pub tool: Option<Tool>,

    #[serde(skip)]
    toml_path: PathBuf,
}

impl PyProject {
    pub fn parse_toml(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.file_name() != Some("pyproject.toml".as_ref()) {
            bail!("{} is not a pyproject.toml", path.display())
        }

        let mut out: PyProject = toml::de::from_str(&fs::read_to_string(path)?)?;
        out.toml_path = path.to_path_buf();
        Ok(out)
    }

    pub fn module_name(&self) -> &str {
        if let Some(tool) = &self.tool {
            if let Some(maturin) = &tool.maturin {
                if let Some(module_name) = &maturin.module_name {
                    return module_name;
                }
            }
        }

        &self.project.name
    }

    /// Return `tool.maturin.python_source` if it exists, which means the project is a mixed Rust/Python project.
    pub fn python_source(&self) -> Option<PathBuf> {
        if let Some(tool) = &self.tool {
            if let Some(maturin) = &tool.maturin {
                if let Some(python_source) = &maturin.python_source {
                    if let Some(base) = self.toml_path.parent() {
                        return Some(base.join(python_source));
                    } else {
                        return Some(PathBuf::from(python_source));
                    }
                }
            }
        }

        None
    }

    /// Return stub generation configuration from `[tool.pyo3-stub-gen]`.
    /// Returns default configuration if the section is not present.
    pub fn stub_gen_config(&self) -> StubGenConfig {
        self.tool
            .as_ref()
            .and_then(|t| t.pyo3_stub_gen.clone())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub maturin: Option<Maturin>,
    #[serde(rename = "pyo3-stub-gen")]
    pub pyo3_stub_gen: Option<StubGenConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Maturin {
    #[serde(rename = "python-source")]
    pub python_source: Option<String>,
    #[serde(rename = "module-name")]
    pub module_name: Option<String>,
}

/// Configuration for `__init__.py` generation.
///
/// This can be:
/// - `false` or unset: Disable generation (default)
/// - `true`: Generate for all modules with re-exports
/// - `["pkg", "pkg.submod"]`: Generate for specific modules only
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GenerateInitPy {
    /// Enable/disable for all modules with re-exports
    All(bool),
    /// Generate for specific modules only
    Modules(Vec<String>),
}

impl Default for GenerateInitPy {
    fn default() -> Self {
        GenerateInitPy::All(false)
    }
}

impl GenerateInitPy {
    /// Check if generation is enabled for a given module name.
    ///
    /// - `All(true)`: Returns `true` for any module
    /// - `All(false)`: Returns `false` for any module
    /// - `Modules(list)`: Returns `true` if the module is in the list
    ///
    /// Module names are normalized (dashes to underscores) before comparison
    /// to match Python's module name requirements.
    pub fn is_enabled_for(&self, module_name: &str) -> bool {
        match self {
            GenerateInitPy::All(enabled) => *enabled,
            GenerateInitPy::Modules(modules) => {
                let normalized_name = module_name.replace('-', "_");
                modules
                    .iter()
                    .any(|m| m.replace('-', "_") == normalized_name)
            }
        }
    }

    /// Check if any generation is enabled.
    pub fn is_enabled(&self) -> bool {
        match self {
            GenerateInitPy::All(enabled) => *enabled,
            GenerateInitPy::Modules(modules) => !modules.is_empty(),
        }
    }
}

/// Configuration options for stub generation from `[tool.pyo3-stub-gen]` in pyproject.toml.
///
/// This struct is marked as `#[non_exhaustive]` to allow adding new configuration
/// options in future versions without breaking backward compatibility.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StubGenConfig {
    /// Whether to use Python 3.12+ `type` statement syntax for type aliases.
    /// Default is `false` (use pre-3.12 `TypeAlias` syntax).
    #[serde(rename = "use-type-statement", default)]
    pub use_type_statement: bool,
    /// Configuration for `__init__.py` generation
    #[serde(rename = "generate-init-py", default)]
    pub generate_init_py: GenerateInitPy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stub_gen_config_true() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            use-type-statement = true
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        assert!(pyproject.stub_gen_config().use_type_statement);
    }

    #[test]
    fn test_stub_gen_config_false() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            use-type-statement = false
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        assert!(!pyproject.stub_gen_config().use_type_statement);
    }

    #[test]
    fn test_stub_gen_config_default() {
        let toml_str = r#"
            [project]
            name = "test"
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        assert!(!pyproject.stub_gen_config().use_type_statement);
    }

    #[test]
    fn test_stub_gen_config_empty_section() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        assert!(!pyproject.stub_gen_config().use_type_statement);
    }

    #[test]
    fn test_generate_init_py_default() {
        let toml_str = r#"
            [project]
            name = "test"
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        assert!(!config.generate_init_py.is_enabled());
        assert!(!config.generate_init_py.is_enabled_for("pkg"));
    }

    #[test]
    fn test_generate_init_py_true() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            generate-init-py = true
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        assert!(config.generate_init_py.is_enabled());
        assert!(config.generate_init_py.is_enabled_for("pkg"));
        assert!(config.generate_init_py.is_enabled_for("any_module"));
    }

    #[test]
    fn test_generate_init_py_false() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            generate-init-py = false
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        assert!(!config.generate_init_py.is_enabled());
        assert!(!config.generate_init_py.is_enabled_for("pkg"));
    }

    #[test]
    fn test_generate_init_py_modules() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            generate-init-py = ["pkg", "pkg.submod"]
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        assert!(config.generate_init_py.is_enabled());
        assert!(config.generate_init_py.is_enabled_for("pkg"));
        assert!(config.generate_init_py.is_enabled_for("pkg.submod"));
        assert!(!config.generate_init_py.is_enabled_for("other"));
    }

    #[test]
    fn test_generate_init_py_dash_underscore_normalization() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            generate-init-py = ["my-package", "my_package.sub-mod"]
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        // Dashes in config should match underscores in module names
        assert!(config.generate_init_py.is_enabled_for("my_package"));
        assert!(config.generate_init_py.is_enabled_for("my-package"));
        assert!(config.generate_init_py.is_enabled_for("my_package.sub_mod"));
        assert!(config.generate_init_py.is_enabled_for("my_package.sub-mod"));
        assert!(!config.generate_init_py.is_enabled_for("other"));
    }

    #[test]
    fn test_generate_init_py_empty_modules() {
        let toml_str = r#"
            [project]
            name = "test"

            [tool.pyo3-stub-gen]
            generate-init-py = []
        "#;
        let pyproject: PyProject = toml::from_str(toml_str).unwrap();
        let config = pyproject.stub_gen_config();
        assert!(!config.generate_init_py.is_enabled());
    }
}
