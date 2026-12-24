//! The patterns of `[history] ignore`.

/// Whether `pattern` matches all of `text`: `*` is any run of characters, line breaks included,
/// and `?` is one character.
pub fn matches(pattern: &str, text: &str) -> bool {
    let (mut p, mut t) = (pattern.chars(), text.chars());
    // Where to go on from when the characters after the last `*` turn out not to match.
    let mut retry: Option<(std::str::Chars, std::str::Chars)> = None;
    loop {
        let before_t = t.clone();
        match (p.next(), t.next()) {
            (Some('*'), _) => {
                t = before_t;
                retry = Some((p.clone(), t.clone()));
            }
            (None, None) => return true,
            (Some('?'), Some(_)) => {}
            (Some(want), Some(got)) if want == got => {}
            _ => {
                let Some((after_star, from)) = &mut retry else {
                    return false;
                };
                if from.next().is_none() {
                    return false;
                }
                p = after_star.clone();
                t = from.clone();
            }
        }
    }
}
