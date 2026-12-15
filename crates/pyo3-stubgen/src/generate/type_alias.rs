use std::{collections::HashSet, fmt};

use pyo3_stub_gen::ImportRef;

use super::qualifier::qualified_for_module;
use crate::{TypeInfo, generate::Import, type_info::TypeAliasInfo};

#[derive(Clone, Debug, PartialEq)]
pub struct TypeAliasDef {
    pub name: &'static str,
    pub type_: TypeInfo,
    pub doc: &'static str,
}

impl From<&TypeAliasInfo> for TypeAliasDef {
    fn from(info: &TypeAliasInfo) -> Self {
        Self {
            name: info.name,
            type_: (info.r#type)(),
            doc: info.doc,
        }
    }
}

impl Import for TypeAliasDef {
    fn import(&self) -> HashSet<ImportRef> {
        // Only return imports from the type itself
        // TypeAlias will be handled conditionally by Module
        self.type_.import.clone()
    }
}

impl fmt::Display for TypeAliasDef {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}: TypeAlias = {}", self.name, self.type_)
    }
}

impl TypeAliasDef {
    /// Format type alias with module-qualified names and syntax based on configuration
    pub fn fmt_with_config(
        &self,
        target_module: &str,
        f: &mut fmt::Formatter,
        use_type_statement: bool,
    ) -> fmt::Result {
        let qualified_type = qualified_for_module(&self.type_, target_module);

        if use_type_statement {
            // Python 3.12+ syntax
            write!(f, "type {} = {}", self.name, qualified_type)
        } else {
            // Pre-3.12 syntax (default)
            write!(f, "{}: TypeAlias = {}", self.name, qualified_type)
        }
    }

    /// Existing method for backward compatibility (uses pre-3.12 syntax)
    pub fn fmt_for_module(&self, target_module: &str, f: &mut fmt::Formatter) -> fmt::Result {
        self.fmt_with_config(target_module, f, false)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    #[test]
    fn test_pre_312_syntax() {
        let alias = TypeAliasDef {
            name: "MyAlias",
            type_: TypeInfo::builtin("int"),
            doc: "",
        };

        let mut output = String::new();
        write!(
            &mut output,
            "{}",
            FormatterWrapper(&alias, "test_module", false)
        )
        .unwrap();
        assert!(output.contains("MyAlias: TypeAlias = int"));
    }

    #[test]
    fn test_312_syntax() {
        let alias = TypeAliasDef {
            name: "MyAlias",
            type_: TypeInfo::builtin("int"),
            doc: "",
        };

        let mut output = String::new();
        write!(
            &mut output,
            "{}",
            FormatterWrapper(&alias, "test_module", true)
        )
        .unwrap();
        assert!(output.contains("type MyAlias = int"));
        assert!(!output.contains("TypeAlias"));
    }

    // Helper struct to test formatting
    struct FormatterWrapper<'a>(&'a TypeAliasDef, &'a str, bool);

    impl<'a> fmt::Display for FormatterWrapper<'a> {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            self.0.fmt_with_config(self.1, f, self.2)
        }
    }
}
