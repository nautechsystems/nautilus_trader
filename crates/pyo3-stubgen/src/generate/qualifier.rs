//! Context-aware type name qualification for Python stub files.
//!
//! This module provides utilities to qualify type identifiers within compound type expressions
//! based on the target module context. For example, `typing.Optional[ClassA]` should become
//! `typing.Optional[sub_mod.ClassA]` when ClassA is from a different module.

use std::collections::HashMap;

use pyo3_stub_gen::{ImportKind, ImportRef, TypeIdentifierRef, TypeInfo};

pub(super) fn qualified_for_module(type_info: &TypeInfo, target_module: &str) -> String {
    let aliases: Vec<_> = type_info
        .import
        .iter()
        .filter_map(|import| {
            let ImportRef::Module(module) = import else {
                return None;
            };

            let module = module.get()?;
            if module == target_module || !type_info.name.contains(module) {
                return None;
            }

            package_module_alias(module, target_module).map(|(_, alias)| (module, alias))
        })
        .collect();

    if type_info.type_refs.is_empty() && aliases.is_empty() {
        return type_info.qualified_name(target_module);
    }

    TypeExpressionQualifier::qualify_expression(
        &type_info.name,
        &type_info.type_refs,
        target_module,
        &aliases,
    )
}

pub(super) fn package_module_alias<'a>(
    module: &'a str,
    package: &str,
) -> Option<(&'a str, &'a str)> {
    let (parent, alias) = module.rsplit_once('.')?;
    (module.split('.').next() == package.split('.').next()).then_some((parent, alias))
}

/// Token types in Python type expressions
#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// Bare identifier (e.g., "ClassA", "int")
    Identifier(String),
    /// Dotted path (e.g., "typing.Optional", "collections.abc.Callable")
    DottedPath(Vec<String>),
    /// Opening bracket: [ or (
    OpenBracket(char),
    /// Closing bracket: ] or )
    CloseBracket(char),
    /// Comma separator
    Comma,
    /// Pipe operator for unions (PEP 604)
    Pipe,
    /// Ellipsis (...)
    Ellipsis,
    /// String literal for forward references
    StringLiteral(char, String),
    Other(char),
    /// Whitespace (preserved for formatting)
    Whitespace(String),
    /// Numeric literal (e.g., "42", "3.14", "-1")
    NumericLiteral(String),
}

/// Tokenizes a Python type expression into tokens.
///
/// Handles:
/// - Identifiers: `ClassA`, `int`, `str`
/// - Dotted paths: `typing.Optional`, `collections.abc.Callable`
/// - Brackets: `[`, `]`, `(`, `)`
/// - Special characters: `,`, `|`, `...`
/// - String literals: `"ForwardRef"`
/// - Whitespace preservation
fn tokenize(expr: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = expr.chars().peekable();
    while let Some(&ch) = chars.peek() {
        match ch {
            // Whitespace
            ' ' | '\t' | '\n' | '\r' => {
                let mut ws = String::new();

                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        ws.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }

                tokens.push(Token::Whitespace(ws));
            }

            // Brackets
            '[' | '(' => {
                tokens.push(Token::OpenBracket(ch));
                chars.next();
            }
            ']' | ')' => {
                tokens.push(Token::CloseBracket(ch));
                chars.next();
            }

            // Comma
            ',' => {
                tokens.push(Token::Comma);
                chars.next();
            }

            // Pipe (union operator)
            '|' => {
                tokens.push(Token::Pipe);
                chars.next();
            }

            // String literals (forward references)
            '"' | '\'' => {
                let quote_char = ch;
                chars.next(); // consume opening quote
                let mut content = String::new();

                while let Some(&c) = chars.peek() {
                    chars.next();

                    if c == quote_char {
                        break;
                    }

                    // Handle escape sequences
                    if c == '\\' {
                        if let Some(&next) = chars.peek() {
                            content.push(c);
                            content.push(next);
                            chars.next();
                        }
                    } else {
                        content.push(c);
                    }
                }

                tokens.push(Token::StringLiteral(quote_char, content));
            }

            // Dot - could be start of ellipsis or part of dotted path
            '.' => {
                // Look ahead for ellipsis
                let mut peek_chars = chars.clone();
                peek_chars.next(); // skip first dot
                if matches!(peek_chars.peek(), Some(&'.')) {
                    peek_chars.next();

                    if matches!(peek_chars.peek(), Some(&'.')) {
                        // It's an ellipsis
                        chars.next();
                        chars.next();
                        chars.next();
                        tokens.push(Token::Ellipsis);
                        continue;
                    }
                }

                tokens.push(Token::Other(ch));
                chars.next();
            }

            // Identifier or dotted path
            _ if ch.is_alphabetic() || ch == '_' => {
                let mut ident = String::new();
                let mut parts = Vec::new();

                // Read first identifier
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }

                parts.push(ident.clone());

                // Check for dotted path
                while let Some(&'.') = chars.peek() {
                    // Look ahead to see if there's an identifier after the dot
                    let mut peek = chars.clone();
                    peek.next(); // skip dot
                    if let Some(&c) = peek.peek() {
                        if c.is_alphabetic() || c == '_' {
                            // It's a dotted path
                            chars.next(); // consume dot
                            ident.clear();

                            while let Some(&c) = chars.peek() {
                                if c.is_alphanumeric() || c == '_' {
                                    ident.push(c);
                                    chars.next();
                                } else {
                                    break;
                                }
                            }

                            parts.push(ident.clone());
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }

                // Create token based on whether it's a dotted path
                if parts.len() > 1 {
                    tokens.push(Token::DottedPath(parts));
                } else {
                    tokens.push(Token::Identifier(parts[0].clone()));
                }
            }

            // Numeric literals (e.g., 42, 3.14, -1)
            _ if ch.is_ascii_digit()
                || (ch == '-' && chars.clone().nth(1).is_some_and(|c| c.is_ascii_digit())) =>
            {
                let mut num = String::new();

                // Handle negative sign
                if ch == '-' {
                    num.push(ch);
                    chars.next();
                }

                // Read digits, dots, and scientific notation
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_digit()
                        || c == '.'
                        || c == 'e'
                        || c == 'E'
                        || c == '+'
                        || c == '-'
                    {
                        // Special handling: dot must be followed by digit for float
                        if c == '.' {
                            let mut peek = chars.clone();
                            peek.next();
                            if !peek.peek().is_some_and(|&d| d.is_ascii_digit()) {
                                break;
                            }
                        }

                        // For +/- in scientific notation, must be after e/E
                        if (c == '+' || c == '-') && !num.ends_with('e') && !num.ends_with('E') {
                            break;
                        }

                        num.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }

                tokens.push(Token::NumericLiteral(num));
            }

            _ => {
                tokens.push(Token::Other(ch));
                chars.next();
            }
        }
    }

    tokens
}

/// Type expression qualifier that rewrites identifiers based on module context.
pub(crate) struct TypeExpressionQualifier;

impl TypeExpressionQualifier {
    /// Qualify a type expression based on the type references
    ///
    /// This rewrites bare identifiers in the expression to add module qualifiers
    /// when necessary, based on the import context.
    ///
    /// # Parameters
    /// - `expr`: The type expression to qualify
    /// - `type_refs`: Map of type names to their module references
    /// - `target_module`: The module where this type expression will be used
    pub(crate) fn qualify_expression(
        expr: &str,
        type_refs: &HashMap<String, TypeIdentifierRef>,
        target_module: &str,
        aliases: &[(&str, &str)],
    ) -> String {
        let tokens = tokenize(expr);
        let mut result = String::new();

        for (index, token) in tokens.iter().enumerate() {
            match token {
                Token::Identifier(name) => {
                    // Check if this identifier needs qualification
                    if let Some(type_ref) = type_refs.get(name) {
                        match type_ref.import_kind {
                            ImportKind::ByName | ImportKind::SameModule => {
                                // Can use unqualified
                                result.push_str(name);
                            }
                            ImportKind::Module => {
                                // Need to qualify with module component
                                if let Some(module_name) = type_ref.module.get() {
                                    // Check if type is from same module as target
                                    if module_name == target_module {
                                        // Same module - use unqualified name
                                        result.push_str(name);
                                    } else {
                                        // Different module - qualify with last component
                                        let module_component =
                                            module_name.rsplit('.').next().unwrap_or(module_name);
                                        result.push_str(module_component);
                                        result.push('.');
                                        result.push_str(name);
                                    }
                                } else {
                                    // No module info, use as-is
                                    result.push_str(name);
                                }
                            }
                        }
                    } else if Self::is_python_builtin(name) {
                        // Known Python builtin or typing construct - use as-is
                        result.push_str(name);
                    } else {
                        // Unknown identifier - preserve as-is
                        result.push_str(name);
                    }
                }
                Token::DottedPath(parts) => {
                    let path = parts.join(".");
                    if let Some((alias, suffix)) = imported_alias(&path, aliases) {
                        result.push_str(alias);
                        result.push_str(suffix);
                        continue;
                    }

                    if is_local_type_path(parts, type_refs, target_module) {
                        result.push_str(&parts[1..].join("."));
                    } else {
                        result.push_str(&path);
                    }
                }
                Token::OpenBracket(ch) | Token::CloseBracket(ch) | Token::Other(ch) => {
                    result.push(*ch);
                }
                Token::Comma => result.push(','),
                Token::Pipe => result.push_str(" | "),
                Token::Ellipsis => result.push_str("..."),
                Token::StringLiteral(quote, s) => {
                    result.push(*quote);
                    if aliases.iter().any(|(module, _)| s.contains(module))
                        && is_type_position(&tokens[..index])
                    {
                        result.push_str(&Self::qualify_expression(
                            s,
                            type_refs,
                            target_module,
                            aliases,
                        ));
                    } else {
                        result.push_str(s);
                    }

                    result.push(*quote);
                }
                Token::Whitespace(value) | Token::NumericLiteral(value) => result.push_str(value),
            }
        }

        result
    }

    /// Check if an identifier is a known Python builtin or typing construct
    #[rustfmt::skip]
    fn is_python_builtin(identifier: &str) -> bool {
        matches!(
            identifier,
            // typing module types
            "Any" | "Optional" | "Union" | "List" | "Dict" | "Tuple" | "Set" |
            "Callable" | "Sequence" | "Mapping" | "Iterable" | "Iterator" |
            "Literal" | "TypeVar" | "Generic" | "Protocol" | "TypeAlias" |
            "Final" | "ClassVar" | "Annotated" | "TypeGuard" | "Never" |
            // builtins
            "int" | "str" | "float" | "bool" | "bytes" | "bytearray" |
            "list" | "dict" | "tuple" | "set" | "frozenset" |
            "object" | "type" | "None" | "Ellipsis" |
            "complex" | "slice" | "range" | "memoryview" |
            // Special
            "typing" | "collections" | "abc" | "builtins"
        )
    }
}

fn is_type_position(prefix: &[Token]) -> bool {
    let mut depth = 0;
    let mut after_comma = false;
    let mut tokens = prefix
        .iter()
        .rev()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .peekable();

    while let Some(token) = tokens.next() {
        match token {
            Token::CloseBracket(_) | Token::Other('}') => depth += 1,
            Token::OpenBracket(_) | Token::Other('{') if depth > 0 => depth -= 1,
            Token::OpenBracket('[') => {
                match typing_form(tokens.peek().copied()) {
                    Some("Literal") => return false,
                    Some("Annotated") if after_comma => return false,
                    _ => {}
                }

                after_comma = false;
            }
            Token::OpenBracket(_) | Token::Other('{') => after_comma = false,
            Token::Comma if depth == 0 => after_comma = true,
            _ => {}
        }
    }

    true
}

fn typing_form(token: Option<&Token>) -> Option<&str> {
    match token {
        Some(Token::Identifier(name)) => Some(name),
        Some(Token::DottedPath(parts)) => match parts.as_slice() {
            [module, name] if matches!(module.as_str(), "typing" | "typing_extensions") => {
                Some(name)
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_local_type_path(
    parts: &[String],
    type_refs: &HashMap<String, TypeIdentifierRef>,
    target_module: &str,
) -> bool {
    let [prefix, name, ..] = parts else {
        return false;
    };

    if parts
        .iter()
        .any(|part| TypeExpressionQualifier::is_python_builtin(part))
    {
        return false;
    }

    match type_refs.get(name) {
        Some(type_ref) => type_ref.module.get() == Some(target_module),
        None => target_module.rsplit('.').next() == Some(prefix),
    }
}

fn imported_alias<'a, 'b>(
    path: &'a str,
    aliases: &[(&str, &'b str)],
) -> Option<(&'b str, &'a str)> {
    aliases
        .iter()
        .filter_map(|(module, alias)| {
            let suffix = path.strip_prefix(module)?;
            suffix.starts_with('.').then_some((*alias, suffix))
        })
        .min_by_key(|(_, suffix)| suffix.len())
}

#[cfg(test)]
mod tests {
    use pyo3_stub_gen::ModuleRef;
    use rstest::rstest;

    use super::*;

    fn qualify_expression(
        expr: &str,
        type_refs: &HashMap<String, TypeIdentifierRef>,
        target_module: &str,
    ) -> String {
        TypeExpressionQualifier::qualify_expression(expr, type_refs, target_module, &[])
    }

    #[test]
    fn test_qualify_imported_package_aliases() {
        let type_info = TypeInfo {
            name: "tuple[pkg.model.Tick, external.model.Tick, pkg.modeling.Trade, typing.Literal['pkg.model.Tick'], *pkg.model.Tail]".to_string(),
            import: ["pkg.model".into(), "external.model".into(), "typing".into()].into(),
            ..TypeInfo::unqualified("")
        };

        assert_eq!(
            qualified_for_module(&type_info, "pkg.adapter"),
            "tuple[model.Tick, external.model.Tick, pkg.modeling.Trade, typing.Literal['pkg.model.Tick'], *model.Tail]"
        );
    }

    #[rstest]
    #[case::forward_reference_and_literal(
        "tuple[list['pkg.model.Tick'], typing.Literal['pkg.model.Tick']]",
        "tuple[list['model.Tick'], typing.Literal['pkg.model.Tick']]"
    )]
    #[case::forward_reference_and_annotation_metadata(
        "typing.Annotated[tuple[int, 'pkg.model.Tick'], ('pkg.model.Tick',)]",
        "typing.Annotated[tuple[int, 'model.Tick'], ('pkg.model.Tick',)]"
    )]
    fn test_qualify_quoted_package_types(#[case] name: &str, #[case] expected: &str) {
        let type_info = TypeInfo {
            import: ["pkg.model".into(), "typing".into()].into(),
            ..TypeInfo::unqualified(name)
        };

        assert_eq!(qualified_for_module(&type_info, "pkg.adapter"), expected);
    }

    #[test]
    fn test_tokenize_simple() {
        let tokens = tokenize("ClassA");
        assert_eq!(tokens, vec![Token::Identifier("ClassA".to_string())]);
    }

    #[test]
    fn test_tokenize_optional() {
        let tokens = tokenize("typing.Optional[ClassA]");
        assert_eq!(
            tokens,
            vec![
                Token::DottedPath(vec!["typing".to_string(), "Optional".to_string()]),
                Token::OpenBracket('['),
                Token::Identifier("ClassA".to_string()),
                Token::CloseBracket(']'),
            ]
        );
    }

    #[test]
    fn test_tokenize_callable() {
        let tokens = tokenize("Callable[[ClassA, str], int]");
        assert_eq!(
            tokens,
            vec![
                Token::Identifier("Callable".to_string()),
                Token::OpenBracket('['),
                Token::OpenBracket('['),
                Token::Identifier("ClassA".to_string()),
                Token::Comma,
                Token::Whitespace(" ".to_string()),
                Token::Identifier("str".to_string()),
                Token::CloseBracket(']'),
                Token::Comma,
                Token::Whitespace(" ".to_string()),
                Token::Identifier("int".to_string()),
                Token::CloseBracket(']'),
            ]
        );
    }

    #[test]
    fn test_tokenize_union() {
        let tokens = tokenize("ClassA | ClassB");
        assert_eq!(
            tokens,
            vec![
                Token::Identifier("ClassA".to_string()),
                Token::Whitespace(" ".to_string()),
                Token::Pipe,
                Token::Whitespace(" ".to_string()),
                Token::Identifier("ClassB".to_string()),
            ]
        );
    }

    #[test]
    fn test_qualify_simple() {
        let mut type_refs = HashMap::new();
        type_refs.insert(
            "ClassA".to_string(),
            TypeIdentifierRef {
                module: ModuleRef::Named("test_package.sub_mod".into()),
                import_kind: ImportKind::Module,
            },
        );

        let result = qualify_expression("ClassA", &type_refs, "test_package");
        assert_eq!(result, "sub_mod.ClassA");
    }

    #[test]
    fn test_qualify_optional() {
        let mut type_refs = HashMap::new();
        type_refs.insert(
            "ClassA".to_string(),
            TypeIdentifierRef {
                module: ModuleRef::Named("test_package.sub_mod".into()),
                import_kind: ImportKind::Module,
            },
        );

        let result = qualify_expression("typing.Optional[ClassA]", &type_refs, "test_package");
        assert_eq!(result, "typing.Optional[sub_mod.ClassA]");
    }

    #[test]
    fn test_qualify_same_module() {
        let mut type_refs = HashMap::new();
        type_refs.insert(
            "ClassA".to_string(),
            TypeIdentifierRef {
                module: ModuleRef::Named("test_package.sub_mod".into()),
                import_kind: ImportKind::SameModule,
            },
        );

        let result = qualify_expression(
            "typing.Optional[ClassA]",
            &type_refs,
            "test_package.sub_mod",
        );
        assert_eq!(result, "typing.Optional[ClassA]");
    }

    #[test]
    fn test_qualify_callable() {
        let mut type_refs = HashMap::new();
        type_refs.insert(
            "ClassA".to_string(),
            TypeIdentifierRef {
                module: ModuleRef::Named("test_package.sub_mod".into()),
                import_kind: ImportKind::Module,
            },
        );

        type_refs.insert(
            "ClassB".to_string(),
            TypeIdentifierRef {
                module: ModuleRef::Named("test_package.other_mod".into()),
                import_kind: ImportKind::Module,
            },
        );

        let result = qualify_expression(
            "collections.abc.Callable[[ClassA, str], ClassB]",
            &type_refs,
            "test_package",
        );
        assert_eq!(
            result,
            "collections.abc.Callable[[sub_mod.ClassA, str], other_mod.ClassB]"
        );
    }

    #[test]
    fn test_qualify_dotted_path_three_parts_same_module() {
        // Test: _core.C.C1 in module "pkg._core" should become C.C1
        let result = qualify_expression("_core.C.C1", &HashMap::new(), "pkg._core");
        assert_eq!(result, "C.C1");
    }

    #[test]
    fn test_qualify_dotted_path_three_parts_different_module() {
        // Test: _core.C.C1 in module "pkg.other" should stay _core.C.C1
        let result = qualify_expression("_core.C.C1", &HashMap::new(), "pkg.other");
        assert_eq!(result, "_core.C.C1");
    }

    #[test]
    fn test_qualify_dotted_path_two_parts_same_module() {
        // Test: _core.C in module "pkg._core" should become C
        let result = qualify_expression("_core.C", &HashMap::new(), "pkg._core");
        assert_eq!(result, "C");
    }

    #[test]
    fn test_tokenize_numeric_literals() {
        // Test integer
        let tokens = tokenize("42");
        assert_eq!(tokens, vec![Token::NumericLiteral("42".to_string())]);

        // Test float
        let tokens = tokenize("3.14");
        assert_eq!(tokens, vec![Token::NumericLiteral("3.14".to_string())]);

        // Test negative integer
        let tokens = tokenize("-1");
        assert_eq!(tokens, vec![Token::NumericLiteral("-1".to_string())]);
    }

    #[test]
    fn test_qualify_numeric_literal_preserved() {
        // Test: numeric literals should be preserved as-is
        let result = qualify_expression("2", &HashMap::new(), "pkg._core");
        assert_eq!(result, "2");

        let result = qualify_expression("1.0", &HashMap::new(), "pkg._core");
        assert_eq!(result, "1.0");
    }

    #[test]
    fn test_external_dotted_path_preserved() {
        // Test: external paths like collections.abc.Callable should NEVER be stripped
        // even if the target module happens to end with a matching component

        // collections.abc.Callable should be preserved even in pkg.collections
        let result = qualify_expression(
            "collections.abc.Callable",
            &HashMap::new(),
            "pkg.collections",
        );
        assert_eq!(result, "collections.abc.Callable");

        // typing.Optional should be preserved as-is
        let result = qualify_expression("typing.Optional", &HashMap::new(), "pkg.typing");
        assert_eq!(result, "typing.Optional");

        // builtins.int should be preserved
        let result = qualify_expression("builtins.int", &HashMap::new(), "pkg.builtins");
        assert_eq!(result, "builtins.int");
    }
}
