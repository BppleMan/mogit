use crate::iter::{Iter, IterMut};
use std::collections::VecDeque;
use std::fmt::{Display, Formatter};

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RingBuffer<T> {
    buffer: VecDeque<T>,
    capacity: usize,
}

impl<T> RingBuffer<T> {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter::new(&self.buffer)
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut::new(&mut self.buffer)
    }
}

impl<T> RingBuffer<T>
where
    T: Eq + PartialEq + Ord + PartialOrd,
{
    pub fn push_front(&mut self, item: T) {
        if let Some((i, _)) = self.buffer.iter().enumerate().find(|(_, b)| *b == &item) {
            self.buffer.swap(0, i);
            return;
        }
        while self.buffer.len() >= self.capacity {
            self.buffer.pop_back();
        }
        self.buffer.push_front(item);
    }

    // 允许尾插，但实际上是覆盖
    pub fn push_back(&mut self, item: T) {
        if self.buffer.contains(&item) {
            return;
        }
        while self.buffer.len() >= self.capacity {
            self.buffer.pop_front();
        }
        self.buffer.push_back(item);
    }
}

impl<T> Default for RingBuffer<T> {
    fn default() -> Self {
        let capacity = 10;
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }
}

impl<T> Display for RingBuffer<T>
where
    T: Display,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for (i, item) in self.buffer.iter().enumerate() {
            if i > 0 {
                write!(f, "->")?;
            }
            write!(f, "{}", item)?;
        }
        Ok(())
    }
}

impl<'a, T> IntoIterator for &'a RingBuffer<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut RingBuffer<T> {
    type Item = &'a mut T;
    type IntoIter = IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

// #[cfg(feature = "serde")]
// impl<T> Serialize for RingBuffer<T>
// where
//     T: Serialize,
// {
//     fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
//     where
//         S: Serializer,
//     {
//         self.buffer.serialize(serializer)
//     }
// }
//
// impl<'de, T> Deserialize<'de> for RingBuffer<T>
// where
//     T: Deserialize<'de>,
// {
//     fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
//     where
//         D: Deserializer<'de>,
//     {
//         let buffer = VecDeque::<String>::deserialize(deserializer)?;
//
//     }
// }
