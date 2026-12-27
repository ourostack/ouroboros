//! Whether two lines are the same but for writing English numbers in words or in digits.

/// True when every word agrees, or is a number in digits on one side and, on the other, words
/// that say that number. Two numbers both in words, or both in digits, must agree exactly.
/// Symbols said as words, such as "$5" for "five dollars", still differ, except "%" and a
/// decimal point.
pub(crate) fn differ_only_in_number_style(a: &str, b: &str) -> bool {
    let (a, b) = (tokens(a), tokens(b));
    let (mut a, mut b) = (a.as_slice(), b.as_slice());
    while let ([x, after_x @ ..], [y, after_y @ ..]) = (a, b) {
        if x == y {
            (a, b) = (after_x, after_y);
        } else if let Some(rest) = after_saying(x, b) {
            (a, b) = (after_x, rest);
        } else if let Some(rest) = after_saying(y, a) {
            (a, b) = (rest, after_y);
        } else {
            return false;
        }
    }
    a.is_empty() && b.is_empty()
}

/// The words of `text`, with "1,000" as "1000", "3.5%" as "3 point 5 percent" and "9pm" as
/// "9 pm". A currency sign or a fraction's slash stays as a word nobody says, so that "$5"
/// never agrees with a bare "five".
fn tokens(text: &str) -> Vec<String> {
    let mut said = String::with_capacity(text.len());
    let (mut after_digit, mut after_word) = (false, false);
    for (i, c) in text.char_indices() {
        let digits_next = || {
            text[i + c.len_utf8()..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count()
        };
        match c {
            '%' => said.push_str(" percent "),
            '.' if after_digit && digits_next() > 0 => said.push_str(" point "),
            ',' if after_digit && digits_next() == 3 => {}
            '/' if after_digit && digits_next() > 0 => said.push_str(" slashsign "),
            '-' | '−' if !after_word && digits_next() > 0 => said.push_str(" minus "),
            '$' | '€' | '£' => said.push_str(" moneysign "),
            _ => said.push(c),
        }
        after_digit = c.is_ascii_digit();
        after_word = c.is_alphanumeric();
    }
    let mut out = Vec::new();
    for word in crate::realtime::folded_words(&said) {
        let (digits, rest) = split_digits(&word);
        if digits.is_empty() || rest.is_empty() || is_ordinal_ending(rest) {
            out.push(word);
        } else {
            out.extend([digits.into(), rest.into()]);
        }
    }
    out
}

fn split_digits(word: &str) -> (&str, &str) {
    let end = word.find(|c: char| !c.is_ascii_digit());
    word.split_at(end.unwrap_or(word.len()))
}

fn is_ordinal_ending(rest: &str) -> bool {
    matches!(rest, "st" | "nd" | "rd" | "th")
}

/// What is left of `words` after they say `number`, if it is in digits and they do.
fn after_saying<'a>(number: &str, words: &'a [String]) -> Option<&'a [String]> {
    readings(number).iter().find_map(|reading| {
        let (said, rest) = words.split_at_checked(reading.len())?;
        (said == reading.as_slice()).then_some(rest)
    })
}

/// The ways to say a number in digits, or none for any other word.
fn readings(number: &str) -> Vec<Vec<String>> {
    let (digits, ending) = split_digits(number);
    let Ok(n) = digits.parse::<u64>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if digits == "0" || !digits.starts_with('0') {
        for and in [false, true] {
            let mut words = Vec::new();
            say(n, and, &mut words);
            out.push(words.clone());
            // "a hundred"
            if n >= 100 && words[0] == "one" {
                words[0] = "a";
                out.push(words);
            }
        }
    }
    if is_ordinal_ending(ending) {
        return out.iter().map(|words| ordinal(words)).collect();
    }
    // "five five five", or the "oh five" of 9:05. "One two" for 12 is a different thing said.
    if digits.len() >= 3 || (digits.len() == 2 && n < 10) {
        for zero in ["zero", "oh"] {
            let digit = |d: u8| match d {
                b'0' => zero,
                _ => SMALL[usize::from(d - b'0')],
            };
            out.push(digits.bytes().map(digit).collect());
        }
    }
    // "twenty twenty-six", "twenty oh six", "nineteen hundred"
    if digits.len() == 4 && n >= 1000 {
        let mut words = Vec::new();
        say(n / 100, false, &mut words);
        match n % 100 {
            0 => words.push("hundred"),
            low => {
                if low < 10 {
                    words.push("oh");
                }
                say(low, false, &mut words);
            }
        }
        out.push(words);
    }
    out.into_iter()
        .map(|words| words.into_iter().map(String::from).collect())
        .collect()
}

const SMALL: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];

/// `n` in words, with `and` as in "two hundred and six".
fn say(n: u64, and: bool, words: &mut Vec<&'static str>) {
    for (size, name) in [(1_000_000, "million"), (1000, "thousand"), (100, "hundred")] {
        if n >= size {
            say(n / size, and, words);
            words.push(name);
            let rest = n % size;
            if rest > 0 {
                if and && rest < 100 {
                    words.push("and");
                }
                say(rest, and, words);
            }
            return;
        }
    }
    let tens = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let mut small = n as usize;
    if small >= 20 {
        words.push(tens[small / 10 - 2]);
        small %= 10;
        if small == 0 {
            return;
        }
    }
    words.push(SMALL[small]);
}

/// "twenty one" as "twenty first".
fn ordinal(cardinal: &[&str]) -> Vec<String> {
    let mut words: Vec<String> = cardinal.iter().map(|w| (*w).into()).collect();
    if let Some(last) = words.last_mut() {
        *last = match last.as_str() {
            "one" => "first".into(),
            "two" => "second".into(),
            "three" => "third".into(),
            "five" => "fifth".into(),
            "eight" => "eighth".into(),
            "nine" => "ninth".into(),
            "twelve" => "twelfth".into(),
            word => match word.strip_suffix('y') {
                Some(stem) => format!("{stem}ieth"),
                None => format!("{word}th"),
            },
        };
    }
    words
}

#[cfg(test)]
mod tests {
    use super::differ_only_in_number_style as same;

    #[test]
    fn a_number_agrees_in_words_and_digits() {
        for (words, digits) in [
            ("It opens at nine today.", "It opens at 9 today."),
            ("At nine thirty.", "At 9:30."),
            ("At nine oh five.", "At 9:05."),
            ("At nine PM.", "At 9pm."),
            ("Twenty-one birds", "21 birds"),
            ("In twenty twenty-six", "In 2026"),
            ("In twenty oh six", "In 2006"),
            ("In two thousand and twenty-six", "In 2026"),
            ("In nineteen hundred", "In 1900"),
            ("five five five, zero one two", "555-012"),
            ("a hundred people", "100 people"),
            ("one hundred and five steps", "105 steps"),
            ("two hundred thousand six", "200,006"),
            ("two million people", "2 million people"),
            ("three million, forty thousand", "3,040,000"),
            ("zero left", "0 left"),
            ("December twenty-first", "December 21st"),
            ("second, third, fourth, fifth", "2nd, 3rd, 4th, 5th"),
            ("eighth, ninth, twelfth, twentieth", "8th, 9th, 12th, 20th"),
            ("the one hundredth", "the 100th"),
            ("three point oh five percent", "3.05%"),
            ("a thirty second timer", "a 30-second timer"),
            ("At twenty. First, call.", "At 20. First, call."),
            ("one hundred, and two left", "100, and 2 left"),
            ("minus five outside", "-5 outside"),
            ("from nine to 5", "from 9 to five"),
        ] {
            assert!(same(words, digits), "{words} / {digits}");
            assert!(same(digits, words), "{digits} / {words}");
        }
    }

    #[test]
    fn a_changed_number_or_word_still_differs() {
        for (asked, said) in [
            ("It opens at nine.", "It opens at 5."),
            ("It opens at nine.", "It opens at 9 9."),
            ("It opens at nine.", "It opens at 9 today."),
            ("It opens at nine.", "It opens 9."),
            ("It opens at nine.", "Understood. It opens at 9."),
            ("one hundred twenty dollars", "one twenty dollars"),
            ("one, two", "twelve"),
            ("one, two", "12"),
            ("ten, five", "105"),
            ("add 1/2 cup", "add 12 cup"),
            ("2-3 days", "23 days"),
            ("the third", "the 3"),
            ("May two, first thing", "May 21st thing"),
            ("three point five", "35"),
            ("3.5", "35"),
            ("twenty", "99999999999999999999999"),
            ("It costs $5.", "It costs five."),
            ("It costs £5.", "It costs five."),
            ("It is -5 outside.", "It is five outside."),
            ("add 1/2 cup", "add one two cup"),
            ("nine", ""),
        ] {
            assert!(!same(asked, said), "{asked} / {said}");
            assert!(!same(said, asked), "{said} / {asked}");
        }
    }
}
