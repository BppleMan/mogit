use std::collections::VecDeque;
use std::collections::vec_deque;

pub struct Iter<'a, T: 'a> {
    buffer: &'a VecDeque<T>,
    index: usize,
    len: usize,
}

impl<'a, T> Iter<'a, T> {
    pub fn new(buffer: &'a VecDeque<T>) -> Self {
        Self {
            buffer,
            index: 0,
            len: buffer.len(),
        }
    }
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.len {
            let item = self.buffer.get(self.index);
            self.index += 1;
            item
        } else {
            None
        }
    }
}

pub struct IterMut<'a, T: 'a> {
    buffer: vec_deque::IterMut<'a, T>,
    index: usize,
    len: usize,
}

impl<'a, T> IterMut<'a, T> {
    pub fn new(buffer: &'a mut VecDeque<T>) -> Self {
        let len = buffer.len();
        Self {
            buffer: buffer.iter_mut(),
            index: 0,
            len,
        }
    }
}

impl<'a, T> Iterator for IterMut<'a, T> {
    type Item = &'a mut T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.len {
            let item = self.buffer.next();
            self.index += 1;
            item
        } else {
            None
        }
    }
}
