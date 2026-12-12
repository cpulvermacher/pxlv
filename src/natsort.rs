//! Natural ("human") sort order on raw bytes: digit runs compare numerically,
//! letters compare ASCII case-insensitively, ties broken by raw bytes.

use std::cmp::Ordering;

pub fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (ca, cb) = (a[i], b[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            // Skip leading zeros, compare by length then digits.
            let si = i;
            let sj = j;
            while i < a.len() && a[i] == b'0' {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' {
                j += 1;
            }
            let di = i;
            let dj = j;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let (na, nb) = (&a[di..i], &b[dj..j]);
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if ord != Ordering::Equal {
                return ord;
            }
            // Same value: fewer leading zeros first.
            let ord = (di - si).cmp(&(dj - sj));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural() {
        let mut v: Vec<&[u8]> = vec![
            b"img10.jpg",
            b"IMG2.jpg",
            b"img1.jpg",
            b"img01.jpg",
            b"a",
            b"B",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            vec![
                &b"a"[..],
                b"B",
                b"img1.jpg",
                b"img01.jpg",
                b"IMG2.jpg",
                b"img10.jpg"
            ]
        );
    }
}
