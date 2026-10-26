//! Small deterministic answers that need no external data or side effects.
//!
//! These parsers accept bounded classes of requests, not individual benchmark
//! prompts. Anything ambiguous or outside the grammar continues to the planner.

use chrono::Local;

pub fn answer(request: &str) -> Option<String> {
    if request.len() > 512 || request.chars().any(char::is_control) {
        return None;
    }
    answer_clock(request).or_else(|| answer_arithmetic(request))
}

fn answer_clock(request: &str) -> Option<String> {
    let lower = request
        .trim()
        .trim_end_matches(['?', '.', '!'])
        .to_ascii_lowercase();
    let interrogative = ["what ", "what's ", "tell me ", "give me ", "show "]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
    if !interrogative {
        return None;
    }
    // Consume the entire request: a local clock cannot answer another city's
    // time, calendar questions or a compound request with additional effects.
    if lower.split_whitespace().any(|word| {
        ![
            "what", "what's", "is", "it", "the", "date", "time", "today", "today's", "current",
            "now", "right", "tell", "give", "show", "me", "and", "local",
        ]
        .contains(&word)
    }) {
        return None;
    }
    let asks_date = lower.contains("date")
        && (lower.contains("today")
            || lower.contains("current")
            || lower.contains("what date is it")
            || lower.contains("what is the date"));
    let asks_time = lower.contains("time")
        && (lower.contains("now")
            || lower.contains("current")
            || lower.contains("right now")
            || lower.contains("what time is it"));
    if !asks_date && !asks_time {
        return None;
    }

    let now = Local::now();
    let mut parts = Vec::with_capacity(2);
    if asks_date {
        parts.push(format!("Today is {}.", now.format("%A, %Y-%m-%d")));
    }
    if asks_time {
        parts.push(format!(
            "It is {} local time (UTC offset {}).",
            now.format("%H:%M:%S"),
            now.format("%:z")
        ));
    }
    Some(parts.join(" "))
}

fn answer_arithmetic(request: &str) -> Option<String> {
    let lower = request
        .trim()
        .trim_end_matches(['?', '.', '!'])
        .to_ascii_lowercase();
    let expression = ["what is ", "what's "]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix))?;
    let tokens = tokenize(expression)?;
    if !tokens.iter().any(|token| token.is_operator()) {
        return None;
    }
    let mut parser = Parser {
        tokens: &tokens,
        index: 0,
    };
    let value = parser.expression()?;
    if parser.index != tokens.len() || !value.is_finite() || value.abs() > 1_000_000_000_000.0 {
        return None;
    }
    Some(format!("The result is {}.", format_number(value)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token {
    Number(f64),
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Percent,
    LeftParen,
    RightParen,
}

impl Token {
    fn is_operator(self) -> bool {
        matches!(
            self,
            Self::Add
                | Self::Subtract
                | Self::Multiply
                | Self::Divide
                | Self::Remainder
                | Self::Percent
        )
    }
}

fn tokenize(expression: &str) -> Option<Vec<Token>> {
    let characters = expression.chars().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut expect_by = false;
    while index < characters.len() {
        let character = characters[index];
        if character.is_whitespace() {
            index += 1;
            continue;
        }
        let token = match character {
            '0'..='9' | '.' => {
                let mut number = String::new();
                let mut decimal_point = false;
                while index < characters.len() {
                    match characters[index] {
                        '0'..='9' => number.push(characters[index]),
                        '.' if !decimal_point => {
                            decimal_point = true;
                            number.push('.');
                        }
                        ',' if index > 0
                            && index + 1 < characters.len()
                            && characters[index - 1].is_ascii_digit()
                            && characters[index + 1].is_ascii_digit() => {}
                        _ => break,
                    }
                    index += 1;
                }
                if number.is_empty() || number == "." {
                    return None;
                }
                let value = number.parse::<f64>().ok()?;
                if !value.is_finite() || value.abs() > 1_000_000_000_000.0 {
                    return None;
                }
                tokens.push(Token::Number(value));
                if tokens.len() > 64 {
                    return None;
                }
                expect_by = false;
                continue;
            }
            '+' => Token::Add,
            '-' | '−' => Token::Subtract,
            '*' | '×' => Token::Multiply,
            '/' | '÷' => Token::Divide,
            '%' => Token::Percent,
            '(' => Token::LeftParen,
            ')' => Token::RightParen,
            'a'..='z' => {
                let start = index;
                while index < characters.len() && characters[index].is_ascii_alphabetic() {
                    index += 1;
                }
                let word = characters[start..index].iter().collect::<String>();
                match word.as_str() {
                    "plus" | "add" => Token::Add,
                    "minus" | "subtract" => Token::Subtract,
                    "times" | "of" => Token::Multiply,
                    "multiplied" | "multiply" => {
                        expect_by = true;
                        Token::Multiply
                    }
                    "divided" | "divide" => {
                        expect_by = true;
                        Token::Divide
                    }
                    "over" => Token::Divide,
                    "mod" | "modulo" => Token::Remainder,
                    "percent" => Token::Percent,
                    "by" if expect_by => {
                        expect_by = false;
                        continue;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        tokens.push(token);
        if !matches!(token, Token::Multiply | Token::Divide) {
            expect_by = false;
        }
        if tokens.len() > 64 {
            return None;
        }
        index += 1;
    }
    (!tokens.is_empty() && !expect_by).then_some(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
}

impl Parser<'_> {
    fn expression(&mut self) -> Option<f64> {
        let mut value = self.term()?;
        loop {
            match self.peek() {
                Some(Token::Add) => {
                    self.index += 1;
                    value += self.term()?;
                }
                Some(Token::Subtract) => {
                    self.index += 1;
                    value -= self.term()?;
                }
                _ => return Some(value),
            }
        }
    }

    fn term(&mut self) -> Option<f64> {
        let mut value = self.unary()?;
        loop {
            match self.peek() {
                Some(Token::Multiply) => {
                    self.index += 1;
                    value *= self.unary()?;
                }
                Some(Token::Divide) => {
                    self.index += 1;
                    let divisor = self.unary()?;
                    if divisor == 0.0 {
                        return None;
                    }
                    value /= divisor;
                }
                Some(Token::Remainder) => {
                    self.index += 1;
                    let divisor = self.unary()?;
                    if divisor == 0.0 {
                        return None;
                    }
                    value %= divisor;
                }
                _ => return Some(value),
            }
        }
    }

    fn unary(&mut self) -> Option<f64> {
        match self.peek() {
            Some(Token::Add) => {
                self.index += 1;
                self.unary()
            }
            Some(Token::Subtract) => {
                self.index += 1;
                Some(-self.unary()?)
            }
            _ => {
                let mut value = self.primary()?;
                while self.peek() == Some(&Token::Percent) {
                    self.index += 1;
                    value /= 100.0;
                }
                Some(value)
            }
        }
    }

    fn primary(&mut self) -> Option<f64> {
        match self.peek().copied()? {
            Token::Number(value) => {
                self.index += 1;
                Some(value)
            }
            Token::LeftParen => {
                self.index += 1;
                let value = self.expression()?;
                (self.peek() == Some(&Token::RightParen)).then_some(())?;
                self.index += 1;
                Some(value)
            }
            _ => None,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.index)
    }
}

fn format_number(value: f64) -> String {
    if value.fract().abs() < 0.0000000001 {
        return format!("{value:.0}");
    }
    let mut formatted = format!("{value:.10}");
    while formatted.ends_with('0') {
        formatted.pop();
    }
    if formatted.ends_with('.') {
        formatted.pop();
    }
    formatted
}

#[cfg(test)]
mod tests {
    use super::answer;

    #[test]
    fn answers_local_date_and_time_from_the_system_clock() {
        let date = answer("What's today's date?").unwrap();
        assert!(date.starts_with("Today is "));
        assert!(date.contains(&chrono::Local::now().format("%Y-%m-%d").to_string()));
        let time = answer("What time is it right now?").unwrap();
        assert!(time.contains("local time (UTC offset "));
        assert!(
            answer("Show the current date")
                .unwrap()
                .starts_with("Today is ")
        );
    }

    #[test]
    fn local_clock_does_not_discard_location_or_followup_qualifiers() {
        for request in [
            "What time is it now in Tokyo?",
            "Show the current date and open Notes",
            "What's today's date in the lunar calendar?",
            "Tell me the current time of my next meeting",
        ] {
            assert!(answer(request).is_none(), "{request}");
        }
    }

    #[test]
    fn evaluates_bounded_natural_language_arithmetic_with_precedence() {
        assert_eq!(
            answer("What's 27 times 14?"),
            Some("The result is 378.".into())
        );
        assert_eq!(
            answer("What is 17% of 2,399?"),
            Some("The result is 407.83.".into())
        );
        assert_eq!(
            answer("What is 2 plus 3 multiplied by 4?"),
            Some("The result is 14.".into())
        );
        assert_eq!(
            answer("What is (12 minus 4) divided by 2?"),
            Some("The result is 4.".into())
        );
    }

    #[test]
    fn refuses_ambiguous_or_unsafe_expressions_and_app_action_requests() {
        for request in [
            "What's 12 divided by 0?",
            "What's 2 plus run this command?",
            "Calculate 17% of 2,399 using Calculator.",
            "What's 2 plus 2 and then open Chrome?",
        ] {
            assert_eq!(answer(request), None, "{request}");
        }
    }
}
