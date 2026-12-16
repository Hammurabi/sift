//! Intern byte strings in a short-lived arena. Only one copy per spelling
//! survives tokenization. The hash selects a bucket, never an identity.
use foldhash::fast::RandomState;
use hashbrown::HashTable;
use std::hash::BuildHasher;

#[derive(Default,Clone,Copy)]
pub(super) struct Word<T> {
    pub hash: u64,
    start: u32,
    len: u32,
    pub value: T,
}

impl<T> Word<T> {
    #[inline(always)]
    pub fn spelling<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        let start = self.start as usize;
        &arena[start..start+self.len as usize]
    }
}

pub(super) struct Lexicon<T> {
    pub hash: RandomState,
    pub arena: Vec<u8>,
    pub table: HashTable<Word<T>>,
}

impl<T: Default> Lexicon<T> {
    pub fn new(estimate: usize) -> Self {
        let n = estimate.min(super::MAX_WORDS);
        Self { hash: RandomState::default(), arena: Vec::with_capacity(n*8),
            table: HashTable::with_capacity(n) }
    }

    /// Inputs are a single range of at most 96 MiB of decoded data, plus
    /// duplicated title prefixes. Its spelling offsets fit in a u32.
    #[inline(always)]
    pub fn intern(&mut self, bytes: &[u8]) -> &mut T {
        let key = self.hash.hash_one(bytes);
        let arena = &mut self.arena;
        let entry = self.table.entry(key, |w| w.hash == key && w.spelling(arena) == bytes, |w| w.hash);
        let word = entry.or_insert_with(|| {
            let start = arena.len() as u32;
            arena.extend_from_slice(bytes);
            Word { hash: key, start, len: bytes.len() as u32, value: T::default() }
        });
        &mut word.into_mut().value
    }

    pub fn len(&self) -> usize { self.table.len() }
}
