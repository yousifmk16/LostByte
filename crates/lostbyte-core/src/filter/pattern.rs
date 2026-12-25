//! `*` and `?` in file names. A typed `delete *.tmp` acts on what fits here, so this is proven:
//! see `proofs` below and `every_short_name_and_pattern`.

/// `name` fits `pattern`, where `*` is any text and `?` any one character. Compares characters
/// as they are: make both lowercase first.
pub fn fits(name: &[char], pattern: &[char]) -> bool {
    let (mut n, mut p, mut star) = (0, 0, None);
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if let Some((at, from)) = star {
            // The last star takes one character more.
            star = Some((at, from + 1));
            p = at + 1;
            n = from + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// What `*` and `?` mean, word for word, for up to 6 characters each: only here to compare
/// [`fits`] with. `rest[n][p]`: the name from `n` on fits the pattern from `p` on.
#[cfg(any(test, kani))]
fn means(name: &[char], pattern: &[char]) -> bool {
    let mut rest = [[false; 7]; 7];
    for n in (0..=name.len()).rev() {
        for p in (0..=pattern.len()).rev() {
            rest[n][p] = if p == pattern.len() {
                n == name.len()
            } else if pattern[p] == '*' {
                // Nothing, or one character and then the star again.
                rest[n][p + 1] || (n < name.len() && rest[n + 1][p])
            } else {
                n < name.len() && (pattern[p] == '?' || pattern[p] == name[n]) && rest[n + 1][p + 1]
            };
        }
    }
    rest[0][0]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text of up to `longest` letters of `letters`.
    fn texts(letters: &[char], longest: usize) -> Vec<Vec<char>> {
        let mut all = vec![Vec::new()];
        let mut from = 0;
        for _ in 0..longest {
            let to = all.len();
            for i in from..to {
                for &c in letters {
                    let mut t = all[i].clone();
                    t.push(c);
                    all.push(t);
                }
            }
            from = to;
        }
        all
    }

    #[test]
    fn every_short_name_and_pattern() {
        // Only whether two characters are the same matters, so the letters stand for any others.
        // `c` is in no pattern: it stands for every character that the pattern does not name.
        let names = texts(&['a', 'b', 'c'], 6);
        let patterns = texts(&['a', 'b', '*', '?'], 6);
        assert_eq!((names.len(), patterns.len()), (1093, 5461));
        for p in &patterns {
            for n in &names {
                assert_eq!(fits(n, p), means(n, p), "{n:?} {p:?}");
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Every name of up to 3 characters against every pattern of `P`, whatever the characters.
    fn agrees<const P: usize>() {
        let pattern: [char; P] = kani::any();
        let name: [char; 3] = kani::any();
        assert!(fits(&name[..0], &pattern) == means(&name[..0], &pattern));
        assert!(fits(&name[..1], &pattern) == means(&name[..1], &pattern));
        assert!(fits(&name[..2], &pattern) == means(&name[..2], &pattern));
        assert!(fits(&name, &pattern) == means(&name, &pattern));
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn a_pattern_of_none_or_one() {
        agrees::<0>();
        agrees::<1>();
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn a_pattern_of_two() {
        agrees::<2>();
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn a_pattern_of_three() {
        agrees::<3>();
    }
}
