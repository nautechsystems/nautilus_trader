use std::{collections::HashSet, fmt};

use super::{deprecated::DeprecatedDisplay, qualifier::qualified_for_module};
use crate::{
    TypeInfo,
    generate::{docstring::normalize_docstring, *},
    type_info::*,
};

/// Definition of a class member.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberDef {
    pub name: &'static str,
    pub r#type: TypeInfo,
    pub doc: &'static str,
    pub default: Option<String>,
    pub deprecated: Option<DeprecatedInfo>,
}

impl Import for MemberDef {
    fn import(&self) -> HashSet<ImportRef> {
        let mut import = self.r#type.import.clone();

        // Add typing_extensions import if deprecated
        if self.deprecated.is_some() {
            import.insert("typing_extensions".into());
        }

        import
    }
}

impl From<&MemberInfo> for MemberDef {
    fn from(info: &MemberInfo) -> Self {
        let doc = if info.doc.is_empty() {
            ""
        } else {
            Box::leak(normalize_docstring(info.doc).into_boxed_str())
        };

        Self {
            name: info.name,
            r#type: (info.r#type)(),
            doc,
            default: info.default.map(|f| f()),
            deprecated: info.deprecated.clone(),
        }
    }
}

impl fmt::Display for MemberDef {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let indent = indent();

        // Constants cannot have deprecated decorators in Python syntax
        // Log a warning if deprecated is present but will be ignored
        if let Some(_deprecated) = &self.deprecated {
            log::warn!(
                "Ignoring #[deprecated] on constant '{}': Python constants cannot have decorators. \
                Consider using a function instead if deprecation is needed.",
                self.name
            );
        }

        write!(f, "{indent}{}: {}", self.name, self.r#type)?;

        if let Some(default) = &self.default {
            write!(f, " = {default}")?;
        }

        writeln!(f)
    }
}

impl MemberDef {
    /// Format member with module-qualified type names
    ///
    /// This method uses the target module context to qualify type identifiers
    /// within compound type expressions based on their source modules.
    pub fn fmt_for_module(
        &self,
        target_module: &str,
        f: &mut fmt::Formatter,
        indent: &str,
    ) -> fmt::Result {
        // Constants cannot have deprecated decorators in Python syntax
        // Log a warning if deprecated is present but will be ignored
        if let Some(_deprecated) = &self.deprecated {
            log::warn!(
                "Ignoring #[deprecated] on constant '{}': Python constants cannot have decorators. \
                Consider using a function instead if deprecation is needed.",
                self.name
            );
        }

        let qualified_type = qualified_for_module(&self.r#type, target_module);
        write!(f, "{indent}{}: {}", self.name, qualified_type)?;

        if let Some(default) = &self.default {
            write!(f, " = {default}")?;
        }

        writeln!(f)
    }
}

pub struct GetterDisplay<'a> {
    pub member: &'a MemberDef,
    pub target_module: &'a str,
}

pub struct SetterDisplay<'a> {
    pub member: &'a MemberDef,
    pub target_module: &'a str,
}

impl fmt::Display for GetterDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let indent = indent();
        let qualified_type = qualified_for_module(&self.member.r#type, self.target_module);

        // Add deprecated decorator if present
        if let Some(deprecated) = &self.member.deprecated {
            writeln!(f, "{indent}{}", DeprecatedDisplay(deprecated))?;
        }

        writeln!(
            f,
            "{indent}@property\n{indent}def {}(self) -> {}: ...",
            escape_keyword(self.member.name),
            qualified_type
        )
    }
}

impl fmt::Display for SetterDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let indent = indent();
        let qualified_type = qualified_for_module(&self.member.r#type, self.target_module);
        // Write setter decorator first, then deprecated decorator
        let name = escape_keyword(self.member.name);
        writeln!(f, "{indent}@{name}.setter")?;

        if let Some(deprecated) = &self.member.deprecated {
            writeln!(f, "{indent}{}", DeprecatedDisplay(deprecated))?;
        }

        writeln!(
            f,
            "{indent}def {name}(self, value: {qualified_type}) -> None: ..."
        )
    }
}
