#[derive(Clone, Copy)]
struct Links {
    prev: Option<usize>,
    next: Option<usize>,
}

/// Doubly linked list of evictable frames, indexed by frame ID.
pub(crate) struct LRUReplacer {
    links: Vec<Option<Links>>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl LRUReplacer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            links: vec![None; capacity],
            head: None,
            tail: None,
        }
    }

    pub(crate) fn least_recent(&self) -> Option<usize> {
        self.tail
    }

    pub(crate) fn pin(&mut self, frame_id: usize) {
        let Some(Links { prev, next }) = self.links[frame_id].take() else {
            return;
        };

        match prev {
            Some(prev) => self.links[prev].as_mut().unwrap().next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.links[next].as_mut().unwrap().prev = prev,
            None => self.tail = prev,
        }
    }

    pub(crate) fn unpin(&mut self, frame_id: usize) {
        self.pin(frame_id);
        self.links[frame_id] = Some(Links {
            prev: None,
            next: self.head,
        });
        match self.head {
            Some(head) => self.links[head].as_mut().unwrap().prev = Some(frame_id),
            None => self.tail = Some(frame_id),
        }
        self.head = Some(frame_id);
    }
}
