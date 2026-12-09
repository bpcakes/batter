use super::{Segment, parse};
use std::collections::HashMap;

pub(in crate::boundary) struct Index {
    root: Node,
    unanalyzed: Vec<usize>,
}

#[derive(Default)]
struct Node {
    ends: Vec<usize>,
    literals: HashMap<Vec<u8>, Node>,
    captures: Vec<(Vec<u8>, Node)>,
    wildcards: Vec<(Vec<u8>, Vec<usize>)>,
}

impl Index {
    pub(in crate::boundary) fn new<R, P>(routers: R) -> Self
    where
        R: IntoIterator,
        R::Item: IntoIterator<Item = P>,
        P: AsRef<str>,
    {
        let mut index = Self {
            root: Node::default(),
            unanalyzed: Vec::new(),
        };
        for (router, patterns) in routers.into_iter().enumerate() {
            for pattern in patterns {
                match parse(pattern.as_ref()) {
                    Some(segments) => index.root.insert(segments, router),
                    None => index.unanalyzed.push(router),
                }
            }
        }
        index
    }

    pub(in crate::boundary) fn candidate(&self, path: &str, from: usize) -> Option<usize> {
        let mut lowest = None;
        lower(&mut lowest, &self.unanalyzed, from);
        if let Some(rest) = path.as_bytes().strip_prefix(b"/") {
            self.root.collect(rest, from, &mut lowest);
        }
        lowest
    }
}

fn lower(lowest: &mut Option<usize>, routers: &[usize], from: usize) {
    if let Some(&router) = routers.iter().find(|&&router| router >= from) {
        *lowest = Some(lowest.map_or(router, |lowest| lowest.min(router)));
    }
}

impl Node {
    fn insert(&mut self, segments: Vec<Segment>, router: usize) {
        let mut node = self;
        for segment in segments {
            node = match segment {
                Segment::Literal(literal) => node.literals.entry(literal).or_default(),
                Segment::Capture(prefix) => {
                    let position =
                        match node.captures.iter().position(|(known, _)| *known == prefix) {
                            Some(position) => position,
                            None => {
                                node.captures.push((prefix, Node::default()));
                                node.captures.len() - 1
                            }
                        };
                    &mut node.captures[position].1
                }
                Segment::Wildcard(prefix) => {
                    match node
                        .wildcards
                        .iter_mut()
                        .find(|(known, _)| *known == prefix)
                    {
                        Some((_, routers)) => routers.push(router),
                        None => node.wildcards.push((prefix, vec![router])),
                    }
                    return;
                }
            };
        }
        node.ends.push(router);
    }

    fn collect(&self, mut rest: &[u8], from: usize, lowest: &mut Option<usize>) {
        let mut node = self;
        loop {
            for (prefix, routers) in &node.wildcards {
                if rest.len() > prefix.len() && rest.starts_with(prefix) {
                    lower(lowest, routers, from);
                }
            }
            let (segment, next) = match rest.iter().position(|&byte| byte == b'/') {
                Some(end) => (&rest[..end], Some(&rest[end + 1..])),
                None => (rest, None),
            };
            for (prefix, capture) in &node.captures {
                if !segment.starts_with(prefix) {
                    continue;
                }
                match next {
                    Some(next) => capture.collect(next, from, lowest),
                    None if segment.len() > prefix.len() => lower(lowest, &capture.ends, from),
                    None => {}
                }
            }
            let Some(literal) = node.literals.get(segment) else {
                return;
            };
            match next {
                Some(next) => (node, rest) = (literal, next),
                None => return lower(lowest, &literal.ends, from),
            }
        }
    }

    fn release_children(&mut self, pending: &mut Vec<Node>) {
        pending.extend(self.literals.drain().map(|(_, node)| node));
        pending.extend(self.captures.drain(..).map(|(_, node)| node));
    }
}

impl Drop for Node {
    // Dismantle the subtree from a work list: dropping nested children in
    // place would recurse once per literal segment of the deepest pattern.
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.release_children(&mut pending);
        while let Some(mut node) = pending.pop() {
            node.release_children(&mut pending);
        }
    }
}
