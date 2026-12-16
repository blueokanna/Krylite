//! Scalar, unkeyed BLAKE3 with a 32-byte digest.

const BLOCK_BYTES: usize = 64;
const CHUNK_BYTES: usize = 1024;
const TREE_LEVELS: usize = 54;

const CHUNK_START: u32 = 1;
const CHUNK_END: u32 = 2;
const PARENT: u32 = 4;
const ROOT: u32 = 8;

const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const fn message_schedule() -> [[usize; 16]; 7] {
    const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
    let mut schedule = [[0; 16]; 7];
    let mut word = 0;
    while word < 16 {
        schedule[0][word] = word;
        word += 1;
    }
    let mut round = 1;
    while round < 7 {
        word = 0;
        while word < 16 {
            schedule[round][word] = schedule[round - 1][PERMUTATION[word]];
            word += 1;
        }
        round += 1;
    }
    schedule
}

const MESSAGE_SCHEDULE: [[usize; 16]; 7] = message_schedule();

#[inline]
fn mix(state: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(x);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(y);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

struct Compression {
    chaining: [u32; 8],
    block: [u32; 16],
    counter: u64,
    bytes: u32,
    flags: u32,
}

impl Compression {
    fn parent(left: [u32; 8], right: [u32; 8]) -> Self {
        let mut block = [0; 16];
        block[..8].copy_from_slice(&left);
        block[8..].copy_from_slice(&right);
        Self {
            chaining: IV,
            block,
            counter: 0,
            bytes: BLOCK_BYTES as u32,
            flags: PARENT,
        }
    }

    fn compress(&self, counter: u64, flags: u32) -> [u32; 8] {
        let mut state = [0; 16];
        state[..8].copy_from_slice(&self.chaining);
        state[8..12].copy_from_slice(&IV[..4]);
        state[12] = counter as u32;
        state[13] = (counter >> 32) as u32;
        state[14] = self.bytes;
        state[15] = flags;

        for schedule in &MESSAGE_SCHEDULE {
            let word = |i: usize| self.block[schedule[i]];
            mix(&mut state, [0, 4, 8, 12], word(0), word(1));
            mix(&mut state, [1, 5, 9, 13], word(2), word(3));
            mix(&mut state, [2, 6, 10, 14], word(4), word(5));
            mix(&mut state, [3, 7, 11, 15], word(6), word(7));
            mix(&mut state, [0, 5, 10, 15], word(8), word(9));
            mix(&mut state, [1, 6, 11, 12], word(10), word(11));
            mix(&mut state, [2, 7, 8, 13], word(12), word(13));
            mix(&mut state, [3, 4, 9, 14], word(14), word(15));
        }
        core::array::from_fn(|i| state[i] ^ state[i + 8])
    }

    fn chaining_value(&self) -> [u32; 8] {
        self.compress(self.counter, self.flags)
    }

    fn root_hash(&self) -> Hash {
        let mut digest = [0; 32];
        for (bytes, word) in digest
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.compress(0, self.flags | ROOT))
        {
            *bytes = word.to_le_bytes();
        }
        Hash(digest)
    }
}

struct Chunk {
    chaining: [u32; 8],
    block: [u8; BLOCK_BYTES],
    block_len: usize,
    compressed_blocks: usize,
}

impl Chunk {
    fn new() -> Self {
        Self {
            chaining: IV,
            block: [0; BLOCK_BYTES],
            block_len: 0,
            compressed_blocks: 0,
        }
    }

    fn len(&self) -> usize {
        self.compressed_blocks * BLOCK_BYTES + self.block_len
    }

    fn block_compression(&self, counter: u64, flags: u32) -> Compression {
        let words = self.block.as_chunks::<4>().0;
        Compression {
            chaining: self.chaining,
            block: core::array::from_fn(|i| u32::from_le_bytes(words[i])),
            counter,
            bytes: self.block_len as u32,
            flags: flags
                | if self.compressed_blocks == 0 {
                    CHUNK_START
                } else {
                    0
                },
        }
    }

    fn update(&mut self, mut input: &[u8], counter: u64) {
        debug_assert!(input.len() <= CHUNK_BYTES - self.len());
        while !input.is_empty() {
            // Hold the last block until another byte confirms it is not the chunk end.
            if self.block_len == BLOCK_BYTES {
                self.chaining = self.block_compression(counter, 0).chaining_value();
                self.compressed_blocks += 1;
                self.block = [0; BLOCK_BYTES];
                self.block_len = 0;
            }
            let take = (BLOCK_BYTES - self.block_len).min(input.len());
            let end = self.block_len + take;
            self.block[self.block_len..end].copy_from_slice(&input[..take]);
            self.block_len = end;
            input = &input[take..];
        }
    }
}

pub(crate) struct Hash([u8; 32]);

impl Hash {
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

pub(crate) struct Hasher {
    chunk: Chunk,
    chunk_index: u64,
    left_subtrees: [[u32; 8]; TREE_LEVELS],
}

impl Hasher {
    pub(crate) fn new() -> Self {
        Self {
            chunk: Chunk::new(),
            chunk_index: 0,
            left_subtrees: [[0; 8]; TREE_LEVELS],
        }
    }

    fn finish_chunk(&mut self) {
        let mut right = self
            .chunk
            .block_compression(self.chunk_index, CHUNK_END)
            .chaining_value();
        // Each set bit in the completed chunk count marks an occupied subtree level.
        // Adding a chunk carries through the lowest occupied levels, merging each pair.
        let next_level = self.chunk_index.trailing_ones() as usize;
        for &left in &self.left_subtrees[..next_level] {
            right = Compression::parent(left, right).chaining_value();
        }
        self.left_subtrees[next_level] = right;
        self.chunk_index += 1;
        self.chunk = Chunk::new();
    }

    pub(crate) fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.chunk.len() == CHUNK_BYTES {
                self.finish_chunk();
            }
            let take = (CHUNK_BYTES - self.chunk.len()).min(input.len());
            let (part, rest) = input.split_at(take);
            self.chunk.update(part, self.chunk_index);
            input = rest;
        }
    }

    pub(crate) fn finalize(&self) -> Hash {
        let mut root = self.chunk.block_compression(self.chunk_index, CHUNK_END);
        let mut occupied_levels = self.chunk_index;
        while occupied_levels != 0 {
            let level = occupied_levels.trailing_zeros() as usize;
            root = Compression::parent(self.left_subtrees[level], root.chaining_value());
            occupied_levels &= occupied_levels - 1;
        }
        root.root_hash()
    }
}

pub(crate) fn hash(input: &[u8]) -> Hash {
    if input.len() <= CHUNK_BYTES {
        let mut chunk = Chunk::new();
        chunk.update(input, 0);
        chunk.block_compression(0, CHUNK_END).root_hash()
    } else {
        let mut hasher = Hasher::new();
        hasher.update(input);
        hasher.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::{Hasher, hash};

    // Generated with the former blake3 1.8.9 dependency for the input byte i % 251.
    const CASES: &[(usize, &str)] = &[
        (
            0,
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
        ),
        (
            1,
            "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213",
        ),
        (
            63,
            "e9bc37a594daad83be9470df7f7b3798297c3d834ce80ba85d6e207627b7db7b",
        ),
        (
            64,
            "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
        ),
        (
            65,
            "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
        ),
        (
            1023,
            "10108970eeda3eb932baac1428c7a2163b0e924c9a9e25b35bba72b28f70bd11",
        ),
        (
            1024,
            "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
        ),
        (
            1025,
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
        ),
        (
            2048,
            "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a",
        ),
        (
            2049,
            "5f4d72f40d7a5f82b15ca2b2e44b1de3c2ef86c426c95c1af0b6879522563030",
        ),
        (
            3072,
            "b98cb0ff3623be03326b373de6b9095218513e64f1ee2edd2525c7ad1e5cffd2",
        ),
        (
            8192,
            "aae792484c8efe4f19e2ca7d371d8c467ffb10748d8a5a1ae579948f718a2a63",
        ),
        (
            8193,
            "bab6c09cb8ce8cf459261398d2e7aef35700bf488116ceb94a36d0f5f1b7bc3b",
        ),
        (
            31755,
            "9bdee484b077fa92cea55a57ffc8e6418ecf8759c4cd309143a1343698faae97",
        ),
    ];

    fn decode_hex(hex: &str) -> [u8; 32] {
        core::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    }

    #[test]
    fn known_answers_across_block_and_tree_boundaries() {
        let bytes: [u8; 31755] = core::array::from_fn(|i| (i % 251) as u8);
        for &(len, hex) in CASES {
            let input = &bytes[..len];
            let expected = decode_hex(hex);
            assert_eq!(hash(input).as_bytes(), &expected, "length {len}");
            for stride in [1, 63, 64, 65, 1023, 1024, 1025] {
                let mut hasher = Hasher::new();
                for part in input.chunks(stride) {
                    hasher.update(part);
                    hasher.update(&[]);
                }
                assert_eq!(
                    hasher.finalize().as_bytes(),
                    &expected,
                    "length {len}, stride {stride}"
                );
            }
        }
    }

    #[test]
    fn finalizing_at_boundaries_allows_more_updates() {
        let bytes: [u8; 8193] = core::array::from_fn(|i| (i % 251) as u8);
        let mut hasher = Hasher::new();
        let mut consumed = 0;
        for &(len, hex) in CASES.iter().take_while(|&&(len, _)| len <= bytes.len()) {
            hasher.update(&bytes[consumed..len]);
            hasher.update(&[]);
            let expected = decode_hex(hex);
            assert_eq!(hasher.finalize().as_bytes(), &expected, "length {len}");
            assert_eq!(hasher.finalize().as_bytes(), &expected, "length {len}");
            consumed = len;
        }
    }
}
