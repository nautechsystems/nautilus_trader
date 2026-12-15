//! Generate Python typing stub file a.k.a. `*.pyi` file.

mod class;
mod deprecated;
pub(crate) mod docstring;
mod enum_;
mod function;
mod member;
mod method;
mod module;
mod parameters;
pub(crate) mod qualifier;
mod stub_info;
mod type_alias;
mod variable;
mod variant_methods;

use std::{borrow::Cow, collections::HashSet};

pub use class::*;
pub use docstring::normalize_docstring;
pub use enum_::*;
pub use function::*;
pub use member::*;
pub use method::*;
pub use module::*;
pub use parameters::*;
use pyo3_stub_gen::ImportRef;
pub use stub_info::*;
pub use type_alias::*;
pub use variable::*;

fn indent() -> &'static str {
    "    "
}

pub trait Import {
    fn import(&self) -> HashSet<ImportRef>;
}

fn escape_keyword(name: &str) -> Cow<'_, str> {
    if matches!(
        name,
        "False"
            | "None"
            | "True"
            | "and"
            | "as"
            | "assert"
            | "async"
            | "await"
            | "break"
            | "class"
            | "continue"
            | "def"
            | "del"
            | "elif"
            | "else"
            | "except"
            | "finally"
            | "for"
            | "from"
            | "global"
            | "if"
            | "import"
            | "in"
            | "is"
            | "lambda"
            | "nonlocal"
            | "not"
            | "or"
            | "pass"
            | "raise"
            | "return"
            | "try"
            | "while"
            | "with"
            | "yield"
    ) {
        Cow::Owned(format!("{name}_"))
    } else {
        Cow::Borrowed(name)
    }
}
