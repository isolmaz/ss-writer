//! The macros a formula defines for itself (`\newcommand`, `\newenvironment`, …) and its
//! `\label`s, resolved before MiTeX sees the formula.
//!
//! MiTeX expands macros too, but without a limit: `\newcommand{\a}{\a}\a` never ends, and a
//! handful of nested doublings fill the memory. It also panics on a `\label` without a name and
//! copies the name of one into the Typst source. A formula has no use for a label.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

use super::{MathError, environment_name};

/// Most bytes the expansions of one formula may produce together.
const MAX_EXPANSION_BYTES: usize = 20_000;

/// Commands that define a macro; each may carry a star.
const DEFINITIONS: [&str; 6] = [
    "newcommand",
    "renewcommand",
    "providecommand",
    "DeclareRobustCommand",
    "newenvironment",
    "renewenvironment",
];

/// A piece of TeX source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Token<'a> {
    /// `\name`.
    Command(&'a str),
    /// `\begin{name}`.
    Begin(&'a str),
    /// `\end{name}`.
    End(&'a str),
    /// `\newenvironment{name}`.
    NewEnvironment(&'a str),
    /// One character, or a control symbol such as `\{`.
    Text(&'a str),
}

impl Token<'_> {
    /// The length of the token in TeX source.
    fn len(&self) -> usize {
        match self {
            Self::Command(name) => "\\".len() + name.len(),
            Self::Begin(name) => "\\begin{}".len() + name.len(),
            Self::End(name) => "\\end{}".len() + name.len(),
            Self::NewEnvironment(name) => "\\newenvironment{}".len() + name.len(),
            Self::Text(text) => text.len(),
        }
    }
}

/// A piece of the text a macro stands for.
#[derive(Debug)]
enum Piece<'a> {
    Token(Token<'a>),
    /// `#1` to `#9`.
    Parameter(usize),
}

#[derive(Debug)]
struct Macro<'a> {
    parameters: usize,
    /// The first argument when a use has no `[…]`; `None` when the argument is not optional.
    default: Option<Vec<Token<'a>>>,
    body: Vec<Piece<'a>>,
}

/// `latex` with its own macros expanded and without definitions and labels.
///
/// # Errors
/// A definition is malformed, an argument is missing, or the expansions grow over
/// [`MAX_EXPANSION_BYTES`].
pub(super) fn expand(latex: &str) -> Result<Cow<'_, str>, MathError> {
    let rewritten = |name: &&str| latex.contains(*name);
    if !DEFINITIONS.iter().chain(&["label"]).any(rewritten) {
        return Ok(Cow::Borrowed(latex));
    }
    // The next token is the last one, so that an expansion can be pushed back.
    let mut input = tokenize(latex);
    input.reverse();
    let mut macros: HashMap<Token<'_>, Macro<'_>> = HashMap::new();
    let mut budget = MAX_EXPANSION_BYTES;
    let mut out = String::with_capacity(latex.len());
    // Where the last command name ends in `out`.
    let mut name_end = None;
    while let Some(token) = input.pop() {
        if let Some(definition) = macros.get(&token) {
            let arguments = arguments(&mut input, definition)
                .ok_or_else(|| MathError::new("a macro is used without its arguments"))?;
            for piece in definition.body.iter().rev() {
                let tokens = match piece {
                    Piece::Token(token) => std::slice::from_ref(token),
                    Piece::Parameter(number) => &*arguments[number - 1],
                };
                // An empty argument takes time as well.
                let len = tokens.iter().map(Token::len).sum::<usize>().max(1);
                budget = budget
                    .checked_sub(len)
                    .ok_or_else(|| MathError::new("the macros of the formula expand too far"))?;
                input.extend(tokens.iter().rev());
            }
            continue;
        }
        match token {
            Token::Command("label") => {
                argument(&mut input).ok_or_else(|| MathError::new("\\label needs a name"))?;
            }
            Token::Command(name) if DEFINITIONS.contains(&name) => {
                define_command(&mut input, &mut macros, name == "providecommand")
                    .ok_or_else(|| MathError::new(format!("\\{name} is malformed")))?;
            }
            Token::NewEnvironment(name) => {
                define_environment(&mut input, &mut macros, name).ok_or_else(|| {
                    MathError::new(format!("the definition of {{{name}}} is malformed"))
                })?;
            }
            Token::Command(name) => {
                out.push('\\');
                out.push_str(name);
                name_end = Some(out.len());
            }
            // Writing to a `String` cannot fail.
            Token::Begin(name) => _ = write!(out, "\\begin{{{name}}}"),
            Token::End(name) => _ = write!(out, "\\end{{{name}}}"),
            Token::Text(text) => {
                // A letter that takes the place of a parameter must not join the name before it.
                if name_end == Some(out.len()) && text.starts_with(is_name_char) {
                    out.push(' ');
                }
                out.push_str(text);
            }
        }
    }
    Ok(Cow::Owned(out))
}

/// Whether `c` can be part of a command name.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '@'
}

/// Splits TeX source into tokens, without its comments.
fn tokenize(latex: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::with_capacity(latex.len());
    let mut rest = latex;
    while let Some(first) = rest.chars().next() {
        if first == '%' {
            // A comment runs to the end of the line.
            rest = rest.trim_start_matches(|c: char| c != '\r' && c != '\n');
            continue;
        }
        let (token, len) = if first == '\\' {
            command(rest)
        } else {
            let len = first.len_utf8();
            (Token::Text(&rest[..len]), len)
        };
        tokens.push(token);
        rest = &rest[len..];
    }
    tokens
}

/// The token made by the backslash that `rest` starts with, and its length.
fn command(rest: &str) -> (Token<'_>, usize) {
    let body = &rest[1..];
    let name = &body[..body.find(|c: char| !is_name_char(c)).unwrap_or(body.len())];
    let end = 1 + name.len();
    if name.is_empty() {
        let len = 1 + body.chars().next().map_or(0, char::len_utf8);
        return (Token::Text(&rest[..len]), len);
    }
    let star = usize::from(rest[end..].starts_with('*'));
    let environment = match name {
        "begin" | "end" => environment_name(rest, end),
        "newenvironment" | "renewenvironment" => environment_name(rest, end + star),
        _ => None,
    };
    match environment {
        Some((environment, next)) => {
            let token = match name {
                "begin" => Token::Begin(environment),
                "end" => Token::End(environment),
                _ => Token::NewEnvironment(environment),
            };
            (token, next)
        }
        None => (Token::Command(name), end),
    }
}

/// Reads `{\name}[count][default]{body}` (after an optional star) and defines the command. An
/// existing definition stays when `keep` is set.
fn define_command<'a>(
    input: &mut Vec<Token<'a>>,
    macros: &mut HashMap<Token<'a>, Macro<'a>>,
    keep: bool,
) -> Option<()> {
    input.pop_if(|token| *token == Token::Text("*"));
    let target = argument(input)?
        .into_iter()
        .find(|token| matches!(token, Token::Command(_)))?;
    let definition = definition(input)?;
    if !(keep && macros.contains_key(&target)) {
        macros.insert(target, definition);
    }
    Some(())
}

/// Reads `[count][default]{begin}{end}` and defines the environment `name`.
fn define_environment<'a>(
    input: &mut Vec<Token<'a>>,
    macros: &mut HashMap<Token<'a>, Macro<'a>>,
    name: &'a str,
) -> Option<()> {
    let begin = definition(input)?;
    let end = Macro {
        parameters: 0,
        default: None,
        body: pieces(argument(input)?, 0)?,
    };
    macros.insert(Token::Begin(name), begin);
    macros.insert(Token::End(name), end);
    Some(())
}

/// Reads `[count][default]{body}`.
fn definition<'a>(input: &mut Vec<Token<'a>>) -> Option<Macro<'a>> {
    let parameters = match optional(input) {
        Some(count) => match count[..] {
            [Token::Text(count)] => count.parse::<usize>().ok()?,
            _ => return None,
        },
        None => 0,
    };
    let default = optional(input).filter(|_| parameters > 0);
    let body = pieces(argument(input)?, parameters)?;
    Some(Macro {
        parameters,
        default,
        body,
    })
}

/// The body of a macro with `parameters` parameters; `None` when it uses one it does not have.
fn pieces(tokens: Vec<Token<'_>>, parameters: usize) -> Option<Vec<Piece<'_>>> {
    let mut pieces = Vec::with_capacity(tokens.len());
    let mut tokens = tokens.into_iter();
    while let Some(token) = tokens.next() {
        pieces.push(if token == Token::Text("#") {
            let Some(Token::Text(number)) = tokens.next() else {
                return None;
            };
            let number = number.parse::<usize>().ok()?;
            if !(1..=parameters).contains(&number) {
                return None;
            }
            Piece::Parameter(number)
        } else {
            Piece::Token(token)
        });
    }
    Some(pieces)
}

/// Takes the arguments of a use of `definition` from `input`.
fn arguments<'m, 'a>(
    input: &mut Vec<Token<'a>>,
    definition: &'m Macro<'a>,
) -> Option<Vec<Cow<'m, [Token<'a>]>>> {
    let mut arguments = Vec::with_capacity(definition.parameters);
    if let Some(default) = &definition.default {
        arguments.push(optional(input).map_or(Cow::Borrowed(&default[..]), Cow::Owned));
    }
    while arguments.len() < definition.parameters {
        arguments.push(Cow::Owned(argument(input)?));
    }
    Some(arguments)
}

/// Takes an argument from `input`: the inside of a `{…}` group, or one token. The `}` that ends
/// the group around the macro is no argument.
fn argument<'a>(input: &mut Vec<Token<'a>>) -> Option<Vec<Token<'a>>> {
    skip_space(input);
    match input.pop()? {
        Token::Text("{") => group(input, "{", "}"),
        Token::Text("}") => None,
        token => Some(vec![token]),
    }
}

/// Takes a `[…]` argument from `input`, if there is one.
fn optional<'a>(input: &mut Vec<Token<'a>>) -> Option<Vec<Token<'a>>> {
    skip_space(input);
    input.pop_if(|token| *token == Token::Text("["))?;
    group(input, "[", "]")
}

fn skip_space(input: &mut Vec<Token<'_>>) {
    while input
        .pop_if(|token| matches!(token, Token::Text(text) if text.trim().is_empty()))
        .is_some()
    {}
}

/// Takes the tokens up to the `close` that ends the group whose `open` is already taken.
fn group<'a>(input: &mut Vec<Token<'a>>, open: &str, close: &str) -> Option<Vec<Token<'a>>> {
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    loop {
        let token = input.pop()?;
        if token == Token::Text(open) {
            depth += 1;
        } else if token == Token::Text(close) {
            if depth == 0 {
                return Some(tokens);
            }
            depth -= 1;
        }
        tokens.push(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formulas_without_macros_and_labels_are_left_alone() {
        for latex in [
            "",
            r"\frac{a}{b} % note",
            r"\begin{aligned} a &= b \end{aligned}",
        ] {
            assert!(matches!(expand(latex), Ok(Cow::Borrowed(same)) if same == latex));
        }
    }

    #[test]
    fn macros_are_replaced_by_what_they_stand_for() {
        let table = [
            (
                r"\newcommand{\R}{\mathbb{R}} x \in \R^2",
                r" x \in \mathbb{R}^2",
            ),
            (r"\newcommand*\half{\frac12}\half", r"\frac12"),
            (r"\newcommand{\norm}[1]{\|#1\|}\norm{x+{y}}", r"\|x+{y}\|"),
            (r"\newcommand{\pair}[2]{(#2,#1)}\pair a {b}", r"(b,a)"),
            // The first argument is optional when it has a default.
            (r"\newcommand{\p}[2][n]{#2^#1}\p{x}\p[k]{y}", r"x^ny^k"),
            // A macro may use another one, whichever was defined first.
            (
                r"\newcommand{\Var}[1]{\E{#1^2}}\newcommand{\E}[1]{E(#1)}\Var{X}",
                r"E(X^2)",
            ),
            (r"\newcommand{\a}{1}\renewcommand{\a}{2}\a", "2"),
            (r"\newcommand{\a}{1}\providecommand{\a}{2}\a", "1"),
            (r"\providecommand{\a}{2}\a", "2"),
            (r"\DeclareRobustCommand{\a}{3}\a", "3"),
            // The letter of an argument stays apart from the command before it.
            (
                r"\newcommand{\up}[1]{\mathrm#1}\up x\up{\pi}",
                r"\mathrm x\mathrm\pi",
            ),
            ("\\newcommand{\\a}{b} % \\a in a comment\n\\a", " \nb"),
            (
                r"\newenvironment{m}[1]{\left#1\begin{matrix}}{\end{matrix}\right.}\begin{m}(a\end{m}",
                r"\left(\begin{matrix}a\end{matrix}\right.",
            ),
            (
                r"\renewenvironment*{ m }{[}{]}\begin{m}a\end{m}\begin{b}\end{b}",
                r"[a]\begin{b}\end{b}",
            ),
            // A macro may define an environment.
            (
                r"\newcommand{\setup}{\newenvironment{m}{[}{]}}\setup\begin{m}a\end{m}",
                "[a]",
            ),
            (r"\newcommand{\a}{x}\{\a\}\\", r"\{x\}\\"),
            (r"\newcommand{\a}{x}\a\", r"x\"),
        ];
        for (latex, expected) in table {
            assert_eq!(expand(latex).unwrap(), expected, "{latex}");
        }
    }

    #[test]
    fn labels_are_dropped() {
        assert_eq!(expand(r"a = b \label{eq: 1}").unwrap(), "a = b ");
        assert_eq!(expand(r"\label{a> #panic() <b}x").unwrap(), "x");
        for latex in [r"x \label", r"{x \label}y", r"{x \label }y"] {
            let error = expand(latex).unwrap_err();
            assert_eq!(error.message, r"\label needs a name", "{latex}");
        }
    }

    #[test]
    fn expansions_may_be_as_long_as_the_limit() {
        // Each use adds exactly the bytes of the body.
        for (body, uses) in [
            ("aaaaaaaaaa", 2000),
            (r"\begin{x}\end{x}", 1250),
            (r"\alpha+\{", 2222),
        ] {
            let formula = |uses: usize| {
                let calls = r"\t".repeat(uses);
                format!(r"\newcommand{{\t}}{{{body}}}{calls}")
            };
            assert_eq!(expand(&formula(uses)).unwrap(), body.repeat(uses));
            assert!(expand(&formula(uses + 1)).is_err(), "{body}");
        }
    }

    #[test]
    fn macros_that_never_stop_growing_are_errors() {
        let doubling: String = ('a'..='z')
            .zip('b'..='z')
            .map(|(name, next)| format!("\\newcommand{{\\{name}}}{{\\{next}\\{next}}}"))
            .chain([r"\a".to_owned()])
            .collect();
        for latex in [
            r"\newcommand{\a}{\a}\a",
            r"\newcommand{\a}{\b}\newcommand{\b}{x\a}\a",
            r"\newcommand{\a}[1]{\a{#1#1}}\a{x}",
            r"\newenvironment{a}{\begin{a}}{\end{a}}\begin{a}\end{a}",
            &doubling[..],
        ] {
            let error = expand(latex).unwrap_err();
            assert_eq!(
                error.message, "the macros of the formula expand too far",
                "{latex}"
            );
        }
    }

    #[test]
    fn malformed_definitions_and_uses_are_errors() {
        let table = [
            (r"\newcommand", r"\newcommand is malformed"),
            (r"\newcommand{\a", r"\newcommand is malformed"),
            (r"\newcommand{a}{b}", r"\newcommand is malformed"),
            (r"\newcommand{\a}", r"\newcommand is malformed"),
            (r"\newcommand{\a}[x]{b}", r"\newcommand is malformed"),
            (r"\newcommand{\a}[12]{b}", r"\newcommand is malformed"),
            (r"\newcommand{\a}[1]{#2}", r"\newcommand is malformed"),
            (r"\newcommand{\a}[1]{#x}", r"\newcommand is malformed"),
            (r"\newcommand{\a}[1]{#}", r"\newcommand is malformed"),
            (r"\newenvironment", r"\newenvironment is malformed"),
            (r"\newenvironment{a}", "the definition of {a} is malformed"),
            (
                r"\newenvironment{a}{b}",
                "the definition of {a} is malformed",
            ),
            (
                r"\newenvironment{a}[1]{#1}{#1}",
                "the definition of {a} is malformed",
            ),
            (
                r"\newcommand{\a}[2]{#1#2}\a x",
                "a macro is used without its arguments",
            ),
            (
                r"\newcommand{\a}[1]{#1}{\a}",
                "a macro is used without its arguments",
            ),
        ];
        for (latex, expected) in table {
            assert_eq!(expand(latex).unwrap_err().message, expected, "{latex}");
        }
    }
}
