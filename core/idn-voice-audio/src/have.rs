//! A resume's `have` (idn-voice.md §V.13.6): the last `seq` a handset got from each
//! talker, as `TALKER:SEQ,…`, in one place for the handset library (which writes it and
//! reads its saved copy) and the server (which reads it).

/// Talkers in a `have` at most: the server reads no more, the library keeps no more (the
/// least recently heard go).
pub const MAX: usize = 256;

/// `TALKER:SEQ,…` read, the first [`MAX`] entries; what can't be read is left out.
pub fn parse<C: FromIterator<(u32, u32)>>(s: &str) -> C {
    s.split(',')
        .take(MAX)
        .filter_map(|p| {
            let (t, q) = p.trim().split_once(':')?;
            Some((t.parse().ok()?, q.parse().ok()?))
        })
        .collect()
}

/// `(talker, seq)` pairs written as `TALKER:SEQ,…`.
pub fn format(pairs: impl IntoIterator<Item = (u32, u32)>) -> String {
    pairs
        .into_iter()
        .map(|(t, s)| format!("{t}:{s}"))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn written_and_read_back() {
        let h: BTreeMap<u32, u32> = parse("17:204, 22:9,bad,3:x");
        assert_eq!(h, BTreeMap::from([(17, 204), (22, 9)]));
        assert_eq!(format(h), "17:204,22:9");
        // No more than the most talkers read.
        let long = format((0..MAX as u32 + 10).map(|t| (t, 1)));
        assert_eq!(parse::<BTreeMap<u32, u32>>(&long).len(), MAX);
    }
}
