//! The ciphers of the standard security handler: RC4, and AES with 128- or
//! 256-bit keys in CBC mode. Tables indexed by secret bytes leak timing, which
//! does not matter here: the keys come from the document itself.

/// RC4 with its key set up, ready to start a message.
#[derive(Clone)]
pub(super) struct Rc4([u8; 256]);

impl Rc4 {
    /// `key` must not be empty.
    pub(super) fn new(key: &[u8]) -> Self {
        let mut state: [u8; 256] = std::array::from_fn(|i| i as u8);
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, j as usize);
        }
        Rc4(state)
    }

    /// Encrypt or decrypt one message in place.
    pub(super) fn apply(&self, data: &mut [u8]) {
        let mut state = self.0;
        let (mut i, mut j) = (0u8, 0u8);
        for byte in data {
            i = i.wrapping_add(1);
            let a = state[i as usize];
            j = j.wrapping_add(a);
            let b = state[j as usize];
            state[i as usize] = b;
            state[j as usize] = a;
            *byte ^= state[a.wrapping_add(b) as usize];
        }
    }
}

const fn double(x: u8) -> u8 {
    (x << 1) ^ (if x & 0x80 != 0 { 0x1b } else { 0 })
}

/// The S-box: the inverse in GF(2^8), then an affine map. `p` runs over all
/// powers of 3 and `q` over their inverses.
const SBOX: [u8; 256] = {
    let mut sbox = [0; 256];
    sbox[0] = 0x63;
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= double(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        sbox[p as usize] =
            q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    sbox
};

const INVERSE_SBOX: [u8; 256] = {
    let mut inverse = [0; 256];
    let mut i = 0;
    while i < 256 {
        inverse[SBOX[i] as usize] = i as u8;
        i += 1;
    }
    inverse
};

/// SubBytes and MixColumns of one byte in the first row of a column; the
/// other rows are the same rotated.
static ENCRYPT: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let s = SBOX[i];
        let s2 = double(s);
        table[i] = u32::from_be_bytes([s2, s, s, s2 ^ s]);
        i += 1;
    }
    table
};

/// The same for InvSubBytes and InvMixColumns.
static DECRYPT: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let s = INVERSE_SBOX[i];
        let s2 = double(s);
        let s4 = double(s2);
        let s8 = double(s4);
        table[i] = u32::from_be_bytes([s8 ^ s4 ^ s2, s8 ^ s, s8 ^ s4 ^ s, s8 ^ s2 ^ s]);
        i += 1;
    }
    table
};

type Block = [u8; 16];

fn load(block: &Block) -> [u32; 4] {
    std::array::from_fn(|i| u32::from_be_bytes(block.as_chunks().0[i]))
}

fn store(state: [u32; 4]) -> Block {
    let mut block = [0; 16];
    for (bytes, word) in block.as_chunks_mut().0.iter_mut().zip(state) {
        *bytes = word.to_be_bytes();
    }
    block
}

fn xor(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// One table lookup per byte, each taken from the column that ShiftRows
/// (`step` 1) or InvShiftRows (`step` 3) moves into place.
fn round(table: &[u32; 256], state: [u32; 4], step: usize) -> [u32; 4] {
    std::array::from_fn(|i| {
        let byte = |row: usize| (state[(i + row * step) % 4] >> (24 - 8 * row)) as usize & 0xff;
        table[byte(0)]
            ^ table[byte(1)].rotate_right(8)
            ^ table[byte(2)].rotate_right(16)
            ^ table[byte(3)].rotate_right(24)
    })
}

/// The last round, which does not mix columns.
fn last_round(sbox: &[u8; 256], state: [u32; 4], step: usize) -> [u32; 4] {
    std::array::from_fn(|i| {
        u32::from_be_bytes(std::array::from_fn(|row| {
            sbox[(state[(i + row * step) % 4] >> (24 - 8 * row)) as usize & 0xff]
        }))
    })
}

/// The round keys of `key`, which is 16 or 32 bytes.
fn expand(key: &[u8]) -> Vec<[u32; 4]> {
    let substitute = |word: u32| u32::from_be_bytes(word.to_be_bytes().map(|b| SBOX[b as usize]));
    let mut words: Vec<u32> = key
        .as_chunks()
        .0
        .iter()
        .map(|&b| u32::from_be_bytes(b))
        .collect();
    let n = words.len();
    let mut constant = 1;
    for i in n..4 * (n + 7) {
        let mut word = words[i - 1];
        if i % n == 0 {
            word = substitute(word.rotate_left(8)) ^ u32::from(constant) << 24;
            constant = double(constant);
        } else if n == 8 && i % n == 4 {
            word = substitute(word);
        }
        words.push(words[i - n] ^ word);
    }
    words.as_chunks().0.to_vec()
}

/// AES encryption in CBC mode, without padding.
pub(super) struct Encryptor(Vec<[u32; 4]>);

impl Encryptor {
    /// `key` is 16 or 32 bytes.
    pub(super) fn new(key: &[u8]) -> Self {
        Encryptor(expand(key))
    }

    fn block(&self, state: [u32; 4]) -> [u32; 4] {
        let last = self.0.len() - 1;
        let mut state = xor(state, self.0[0]);
        for key in &self.0[1..last] {
            state = xor(round(&ENCRYPT, state, 1), *key);
        }
        xor(last_round(&SBOX, state, 1), self.0[last])
    }

    /// Encrypt the whole blocks of `data` in place.
    pub(super) fn cbc(&self, iv: &Block, data: &mut [u8]) {
        let mut previous = load(iv);
        for block in data.as_chunks_mut().0 {
            previous = self.block(xor(load(block), previous));
            *block = store(previous);
        }
    }
}

/// AES decryption in CBC mode.
#[derive(Clone)]
pub(super) struct Decryptor(Vec<[u32; 4]>);

impl Decryptor {
    /// `key` is 16 or 32 bytes.
    pub(super) fn new(key: &[u8]) -> Self {
        // Backwards, with InvMixColumns moved ahead of adding the key.
        let mut keys = expand(key);
        keys.reverse();
        let last = keys.len() - 1;
        for key in &mut keys[1..last] {
            // DECRYPT undoes SubBytes too, so apply that first.
            let substituted =
                key.map(|w| u32::from_be_bytes(w.to_be_bytes().map(|b| SBOX[b as usize])));
            *key = round(&DECRYPT, substituted, 0);
        }
        Decryptor(keys)
    }

    fn block(&self, state: [u32; 4]) -> [u32; 4] {
        let last = self.0.len() - 1;
        let mut state = xor(state, self.0[0]);
        for key in &self.0[1..last] {
            state = xor(round(&DECRYPT, state, 3), *key);
        }
        xor(last_round(&INVERSE_SBOX, state, 3), self.0[last])
    }

    /// Decrypt one block on its own (with an IV of zeros, or in ECB mode).
    pub(super) fn single(&self, block: &Block) -> Block {
        store(self.block(load(block)))
    }

    /// Decrypt a message that starts with its IV and ends with PKCS #5
    /// padding, in place, removing both. False, leaving `data` as it was, if
    /// it is not such a message; an empty one, or an IV alone, is an empty
    /// message.
    #[must_use]
    pub(super) fn message(&self, data: &mut Vec<u8>) -> bool {
        let (blocks, rest) = data.as_chunks_mut::<16>();
        if !rest.is_empty() {
            return false;
        }
        let [.., before, last] = blocks else {
            data.clear();
            return true;
        };
        // The padding first, while `data` is still whole.
        let end = store(xor(self.block(load(last)), load(before)));
        let padding = end[15] as usize;
        if !(1..=16).contains(&padding) || end[16 - padding..].iter().any(|&b| b != end[15]) {
            return false;
        }
        // Each block goes one place down, over the block it was chained to.
        let mut previous = load(&blocks[0]);
        for i in 1..blocks.len() {
            let block = load(&blocks[i]);
            blocks[i - 1] = store(xor(self.block(block), previous));
            previous = block;
        }
        data.truncate(data.len() - 16 - padding);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rc4_is_right() {
        for (key, plain, cipher) in [
            ("Key", "Plaintext", "bbf316e8d940af0ad3"),
            ("Wiki", "pedia", "1021bf0420"),
        ] {
            let mut data = plain.as_bytes().to_vec();
            Rc4::new(key.as_bytes()).apply(&mut data);
            assert_eq!(data, bytes(cipher));
        }
    }

    /// The examples of FIPS 197, appendix C.
    #[test]
    fn aes_is_right() {
        let plain = bytes("00112233445566778899aabbccddeeff");
        for (size, cipher) in [
            (16, "69c4e0d86a7b0430d8cdb78070b4c55a"),
            (32, "8ea2b7ca516745bfeafc49904b496089"),
        ] {
            let key: Vec<u8> = (0..size).collect();
            let mut data = plain.clone();
            Encryptor::new(&key).cbc(&[0; 16], &mut data);
            assert_eq!(data, bytes(cipher));
            let single = Decryptor::new(&key).single(data[..].try_into().unwrap());
            assert_eq!(single[..], plain);
        }
    }

    #[test]
    fn messages_lose_their_iv_and_padding() {
        let key = [7; 32];
        let encrypt = |plain: &[u8]| {
            let iv = [9; 16];
            let mut data = plain.to_vec();
            Encryptor::new(&key).cbc(&iv, &mut data);
            [&iv[..], &data].concat()
        };
        let aes = Decryptor::new(&key);
        for len in 0..70 {
            let plain: Vec<u8> = (0..len).collect();
            let padding = 16 - len % 16;
            let mut data = encrypt(&[&plain[..], &vec![padding; padding as usize]].concat());
            assert!(aes.message(&mut data));
            assert_eq!(data, plain);
        }
        // Empty, or an IV alone.
        for len in [0, 16] {
            let mut data = vec![1; len];
            assert!(aes.message(&mut data));
            assert!(data.is_empty());
        }
        // Not whole blocks, or padding of no length, too much, or uneven.
        for data in [
            vec![1; 33],
            vec![1; 5],
            encrypt(&[0; 16]),
            encrypt(&[17; 32]),
            encrypt(&[[3; 14], [4; 14]].concat()[..16]),
        ] {
            let mut left = data.clone();
            assert!(!aes.message(&mut left));
            assert_eq!(left, data);
        }
    }
}
