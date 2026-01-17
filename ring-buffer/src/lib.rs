pub mod iter;
pub mod ring_buffer;

pub fn add(left: u64, right: u64) -> u64 {
    left + right
}

#[cfg(test)]
mod tests {
    use super::ring_buffer::RingBuffer;
    use super::*;

    #[test]
    fn it_works() {
        let result = add(2, 2);
        assert_eq!(result, 4);
    }

    #[test]
    fn iter_mut_allows_mutation() {
        let mut buf: RingBuffer<i32> = RingBuffer::default();
        buf.push_back(1);
        buf.push_back(2);
        buf.push_back(3);

        for v in buf.iter_mut() {
            *v += 10;
        }

        let collected: Vec<_> = buf.iter().copied().collect();
        assert_eq!(collected, vec![11, 12, 13]);
    }

    #[test]
    fn with_capacity_reports_capacity_and_empty() {
        let buf: RingBuffer<i32> = RingBuffer::with_capacity(5);
        assert_eq!(buf.capacity(), 5);
        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn push_back_overwrites_front_when_full() {
        let mut buf: RingBuffer<i32> = RingBuffer::with_capacity(2);
        buf.push_back(1);
        buf.push_back(2);
        buf.push_back(3); // should drop the oldest (1)

        let collected: Vec<_> = buf.iter().copied().collect();
        assert_eq!(collected, vec![2, 3]);
    }

    #[test]
    fn push_front_overwrites_back_when_full() {
        let mut buf: RingBuffer<i32> = RingBuffer::with_capacity(2);
        buf.push_front(1);
        buf.push_front(2);
        buf.push_front(3); // should drop the oldest at the back (1)

        let collected: Vec<_> = buf.iter().copied().collect();
        assert_eq!(collected, vec![3, 2]);
    }
}
