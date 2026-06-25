use std::collections::HashMap;

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum CommandArg {
    One(String),
    Many(Vec<String>),
}

impl CommandArg {
    pub fn many<I, T>(values: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        Self::Many(
            values
                .into_iter()
                .map(|value| value.as_ref().to_string())
                .collect(),
        )
    }
}

impl<T> From<T> for CommandArg
where
    T: AsRef<str>,
{
    fn from(value: T) -> Self {
        Self::One(value.as_ref().to_string())
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct CommandArgs(pub(crate) HashMap<String, CommandArg>);

impl CommandArgs {
    pub fn empty() -> Self {
        Self::default()
    }
}

impl From<()> for CommandArgs {
    fn from(_: ()) -> Self {
        Self::empty()
    }
}

impl From<HashMap<String, String>> for CommandArgs {
    fn from(value: HashMap<String, String>) -> Self {
        Self(
            value
                .into_iter()
                .map(|(key, value)| (key, CommandArg::One(value)))
                .collect(),
        )
    }
}

impl From<HashMap<String, CommandArg>> for CommandArgs {
    fn from(value: HashMap<String, CommandArg>) -> Self {
        Self(value)
    }
}

impl<K, V, const N: usize> From<[(K, V); N]> for CommandArgs
where
    K: Into<String>,
    V: Into<CommandArg>,
{
    fn from(value: [(K, V); N]) -> Self {
        Self(
            value
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

trait IntoCommandArgPair {
    fn into_pair(self) -> (String, CommandArg);
}

impl<K, V> IntoCommandArgPair for (K, V)
where
    K: Into<String>,
    V: Into<CommandArg>,
{
    fn into_pair(self) -> (String, CommandArg) {
        (self.0.into(), self.1.into())
    }
}

macro_rules! impl_tuple_command_args {
    ($(($ty:ident, $value:ident)),+) => {
        impl<$($ty),+> From<($($ty,)+)> for CommandArgs
        where
            $($ty: IntoCommandArgPair,)+
        {
            fn from(value: ($($ty,)+)) -> Self {
                let ($($value,)+) = value;
                let mut args = HashMap::new();
                $(
                    let (key, arg) = $value.into_pair();
                    args.insert(key, arg);
                )+
                Self(args)
            }
        }
    };
}

impl_tuple_command_args!((A, a), (B, b));
impl_tuple_command_args!((A, a), (B, b), (C, c));
impl_tuple_command_args!((A, a), (B, b), (C, c), (D, d));
impl_tuple_command_args!((A, a), (B, b), (C, c), (D, d), (E, e));
impl_tuple_command_args!((A, a), (B, b), (C, c), (D, d), (E, e), (F, f));
