use std::borrow::Cow;
use std::path::Path;

pub trait FsHandler {
    type Appender;

    fn path(&self) -> &Path;

    fn name(&self) -> Cow<'_, str>;

    fn file(self, name: impl AsRef<str>, content: Option<impl Into<String>>) -> Self;

    fn dir(self, name: impl AsRef<str>) -> Self;

    fn dir_recursive<F>(self, name: impl AsRef<str>, appender: F) -> Self
    where
        F: FnOnce(Self::Appender) -> Self::Appender;
}
