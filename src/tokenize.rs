use rustc_hash::FxHashMap;

const MAX_TOKEN_CHARS: usize = 40;

fn starts_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn continues_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn run(word: &[u8], from: usize, keep: impl Fn(u8) -> bool) -> usize {
    word[from..].iter().take_while(|&&byte| keep(byte)).count()
}

fn parts(word: &[u8], mut emit: impl FnMut(&[u8])) -> usize {
    let mut count = 0;
    let mut at = 0;
    while at < word.len() {
        let byte = word[at];
        let length = if byte.is_ascii_uppercase() {
            let capitals = run(word, at, |b| b.is_ascii_uppercase());
            let lowercase_follows = word.get(at + capitals).is_some_and(u8::is_ascii_lowercase);
            if lowercase_follows && capitals >= 2 {
                capitals - 1
            } else if lowercase_follows {
                1 + run(word, at + 1, |b| b.is_ascii_lowercase())
            } else {
                capitals
            }
        } else if byte.is_ascii_lowercase() {
            run(word, at, |b| b.is_ascii_lowercase())
        } else if byte.is_ascii_digit() {
            run(word, at, |b| b.is_ascii_digit())
        } else {
            at += 1;
            continue;
        };
        emit(&word[at..at + length]);
        count += 1;
        at += length;
    }
    count
}

pub fn for_each_token(text: &[u8], mut emit: impl FnMut(&str)) {
    let mut lowered = String::with_capacity(MAX_TOKEN_CHARS);
    let mut send = |piece: &[u8], emit: &mut dyn FnMut(&str)| {
        lowered.clear();
        lowered.extend(piece.iter().map(|byte| byte.to_ascii_lowercase() as char));
        emit(&lowered);
    };

    let mut at = 0;
    while at < text.len() {
        let length = if starts_word(text[at]) {
            run(text, at, continues_word)
        } else if text[at].is_ascii_digit() {
            run(text, at, |b| b.is_ascii_digit())
        } else {
            at += 1;
            continue;
        };
        let word = &text[at..at + length];
        at += length;
        if length > MAX_TOKEN_CHARS {
            continue;
        }
        let pieces = parts(word, |piece| send(piece, &mut emit));
        if pieces > 1 {
            send(word, &mut emit);
        }
    }
}

pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_token(text.as_bytes(), |token| out.push(token.to_string()));
    out
}

pub fn count(text: &[u8], counts: &mut FxHashMap<String, u32>) -> u32 {
    counts.clear();
    let mut total = 0;
    for_each_token(text, |token| {
        total += 1;
        match counts.get_mut(token) {
            Some(seen) => *seen += 1,
            None => {
                counts.insert(token.to_string(), 1);
            }
        }
    });
    total
}

pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms = tokens(query);
    terms.sort();
    terms.dedup();
    terms
}

#[cfg(test)]
mod tests {
    use super::tokens;

    #[test]
    fn splits_camel_and_snake_case_and_keeps_the_whole_word() {
        assert_eq!(
            tokens("parseHTTPResponse"),
            ["parse", "http", "response", "parsehttpresponse"]
        );
        assert_eq!(
            tokens("unused_import"),
            ["unused", "import", "unused_import"]
        );
        assert_eq!(tokens("FURB118"), ["furb", "118", "furb118"]);
    }

    #[test]
    fn single_part_words_are_not_repeated() {
        assert_eq!(tokens("fn main() { 42 }"), ["fn", "main", "42"]);
    }

    #[test]
    fn digits_before_letters_are_separate_words() {
        assert_eq!(tokens("123abc"), ["123", "abc"]);
    }

    #[test]
    fn very_long_words_are_dropped() {
        assert!(tokens(&"a".repeat(41)).is_empty());
        assert_eq!(tokens(&"a".repeat(40)).len(), 1);
    }

    #[test]
    fn a_lone_underscore_produces_nothing() {
        assert!(tokens("_ __").is_empty());
    }
}
