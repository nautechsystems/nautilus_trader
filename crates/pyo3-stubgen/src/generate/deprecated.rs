use std::fmt;

use pyo3_stub_gen::type_info::DeprecatedInfo;

pub(super) struct DeprecatedDisplay<'a>(pub(super) &'a DeprecatedInfo);

impl fmt::Display for DeprecatedDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "@typing_extensions.deprecated(")?;

        match (&self.0.since, &self.0.note) {
            (Some(since), Some(note)) => {
                write!(f, "\"[Since {since}] {note}\"")?;
            }
            (Some(since), None) => {
                write!(f, "\"[Since {since}]\"")?;
            }
            (None, Some(note)) => {
                write!(f, "\"{note}\"")?;
            }
            (None, None) => {
                write!(f, "\"\"")?;
            }
        }

        write!(f, ")")
    }
}
