//! Describe parsed operations without evaluating variables or executing formulas.

const MAX_NODES: usize = 64;
const MAX_STEPS: usize = 10;

pub(super) fn calculation(formula: &str) -> Option<String> {
    let formula = [("$$", "$$"), ("$", "$"), ("\\(", "\\)"), ("\\[", "\\]")]
        .into_iter()
        .find_map(|(start, end)| formula.strip_prefix(start)?.strip_suffix(end))
        .unwrap_or(formula)
        .trim();
    let (expression, spreadsheet) = if let Some((left, right)) = formula.split_once('=') {
        let left = left.trim();
        if !left.is_empty() && !identifier(left) {
            return None;
        }
        (right, left.is_empty())
    } else {
        (formula, false)
    };
    let mut parser = Parser {
        rest: expression,
        spreadsheet,
        remaining: MAX_NODES,
    };
    let parsed = parser.expression(1)?;
    if !parser.rest.trim().is_empty() {
        return None;
    }
    let mut steps = Vec::new();
    parsed.value(&mut steps)?;
    match steps.len() {
        0 => None,
        1 => steps.pop(),
        _ => Some(
            steps
                .into_iter()
                .enumerate()
                .map(|(index, step)| format!("{}. {step}", index + 1))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

fn identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_alphanumeric() || ch == '_')
}

fn cell(value: &str) -> bool {
    let value = value.strip_prefix('$').unwrap_or(value);
    let columns = value.bytes().take_while(u8::is_ascii_alphabetic).count();
    let row = &value[columns..];
    let row = row.strip_prefix('$').unwrap_or(row);
    (1..=3).contains(&columns) && row.parse::<u32>().is_ok_and(|number| number > 0)
}

#[derive(Clone, Copy)]
enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Power,
}

impl Operator {
    fn read(character: char) -> Option<(Self, u8)> {
        Some(match character {
            '+' => (Self::Add, 1),
            '-' | '−' => (Self::Subtract, 1),
            '*' | '×' | '·' => (Self::Multiply, 2),
            '/' | '÷' => (Self::Divide, 2),
            '^' => (Self::Power, 3),
            _ => return None,
        })
    }

    fn describe(self, left: &str, right: &str) -> String {
        match self {
            Self::Add => format!("Add {right} to {left}."),
            Self::Subtract => format!("Subtract {right} from {left}."),
            Self::Multiply => format!("Multiply {left} by {right}."),
            Self::Divide => format!("Divide {left} by {right}."),
            Self::Power => format!("Raise {left} to the power of {right}."),
        }
    }
}

enum Expr<'a> {
    Atom(&'a str),
    Cells(&'a str, &'a str),
    Negative(Box<Self>),
    Binary(Operator, Box<Self>, Box<Self>),
    Call(&'a str, Vec<Self>),
}

impl Expr<'_> {
    fn value(&self, steps: &mut Vec<String>) -> Option<String> {
        let step = match self {
            Self::Atom(value) => return Some(format!("`{value}`")),
            Self::Cells(first, last) => {
                return Some(format!("the cells from `{first}` through `{last}`"));
            }
            Self::Negative(value) if !matches!(value.as_ref(), Self::Cells(..)) => {
                format!("Negate {}.", value.value(steps)?)
            }
            Self::Binary(operator, left, right)
                if !matches!(left.as_ref(), Self::Cells(..))
                    && !matches!(right.as_ref(), Self::Cells(..)) =>
            {
                operator.describe(&left.value(steps)?, &right.value(steps)?)
            }
            Self::Call(name, arguments) => {
                let name = name.to_ascii_lowercase();
                if arguments
                    .iter()
                    .any(|argument| matches!(argument, Self::Cells(..)))
                    && !matches!(
                        name.as_str(),
                        "sum" | "product" | "average" | "min" | "max" | "count"
                    )
                {
                    return None;
                }
                let values = arguments
                    .iter()
                    .map(|arg| arg.value(steps))
                    .collect::<Option<Vec<_>>>()?
                    .join(", ");
                match (name.as_str(), arguments.len()) {
                    ("sum", _) => format!("Add the numeric values in {values}."),
                    ("product", _) => format!("Multiply the numeric values in {values}."),
                    ("average", _) => {
                        format!("Find the arithmetic mean of the numeric values in {values}.")
                    }
                    ("min", _) => format!("Find the smallest numeric value in {values}."),
                    ("max", _) => format!("Find the largest numeric value in {values}."),
                    ("count", _) => format!("Count the numeric values in {values}."),
                    ("sqrt", 1) => format!("Take the square root of {values}."),
                    ("abs", 1) => format!("Take the absolute value of {values}."),
                    ("ln", 1) => format!("Take the natural logarithm of {values}."),
                    ("sin", 1) => format!("Take the sine of {values}."),
                    ("cos", 1) => format!("Take the cosine of {values}."),
                    ("tan", 1) => format!("Take the tangent of {values}."),
                    _ => return None,
                }
            }
            _ => return None,
        };
        if steps.len() == MAX_STEPS {
            return None;
        }
        steps.push(step);
        Some(format!("the result of step {}", steps.len()))
    }
}

struct Parser<'a> {
    rest: &'a str,
    spreadsheet: bool,
    remaining: usize,
}

impl<'a> Parser<'a> {
    fn expression(&mut self, minimum: u8) -> Option<Expr<'a>> {
        self.remaining = self.remaining.checked_sub(1)?;
        let mut left = self.primary()?;
        while let Some((operator, precedence)) = self.peek().and_then(Operator::read) {
            if precedence < minimum {
                break;
            }
            if self.spreadsheet && matches!(operator, Operator::Power) {
                return None;
            }
            self.advance();
            let next = precedence + u8::from(!matches!(operator, Operator::Power));
            let right = self.expression(next)?;
            left = Expr::Binary(operator, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn primary(&mut self) -> Option<Expr<'a>> {
        match self.peek()? {
            '(' => {
                self.advance();
                let value = self.expression(1)?;
                self.consume(')').then_some(value)
            }
            '-' | '−' => {
                self.advance();
                Some(Expr::Negative(Box::new(self.expression(3)?)))
            }
            character if character.is_ascii_digit() || character == '.' => {
                let value = self.take(|ch| ch.is_ascii_digit() || ch == '.');
                value
                    .parse::<f64>()
                    .is_ok_and(f64::is_finite)
                    .then_some(Expr::Atom(value))
            }
            _ => {
                let name = self.take(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'));
                let name_is_cell = self.spreadsheet && cell(name);
                if !name_is_cell && !identifier(name) {
                    return None;
                }
                if self.spreadsheet && self.consume(':') {
                    let right = self.take(|ch| ch.is_ascii_alphanumeric() || ch == '$');
                    return (name_is_cell && cell(right)).then_some(Expr::Cells(name, right));
                }
                if self.consume('(') {
                    let mut arguments = vec![self.expression(1)?];
                    while arguments.len() < 8 && self.consume(',') {
                        arguments.push(self.expression(1)?);
                    }
                    return self.consume(')').then_some(Expr::Call(name, arguments));
                }
                Some(Expr::Atom(name))
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.rest.trim_start().chars().next()
    }

    fn advance(&mut self) {
        self.rest = self.rest.trim_start();
        if let Some(ch) = self.rest.chars().next() {
            self.rest = &self.rest[ch.len_utf8()..];
        }
    }

    fn consume(&mut self, character: char) -> bool {
        if self.peek() != Some(character) {
            return false;
        }
        self.advance();
        true
    }

    fn take(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest.trim_start();
        let end = rest
            .char_indices()
            .find(|(_, ch)| !keep(*ch))
            .map_or(rest.len(), |(index, _)| index);
        self.rest = &rest[end..];
        &rest[..end]
    }
}
