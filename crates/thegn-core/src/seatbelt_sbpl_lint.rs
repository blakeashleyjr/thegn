//! Small Linux-usable syntax and vocabulary lint for rendered SBPL fixtures.

use crate::seatbelt_sbpl::Op;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    Atom(String),
    String(String),
    Regex(String),
    List(Vec<Expr>),
}

/// Validate the emitted subset of SBPL used by the shared writer.
pub fn lint(input: &str) -> Result<(), String> {
    let forms = Parser { input, offset: 0 }.parse_all()?;
    if !matches!(forms.first(), Some(Expr::List(items)) if atom(items.first()) == Some("version") && atom(items.get(1)) == Some("1"))
    {
        return Err("profile must begin with (version 1)".to_owned());
    }
    for form in forms.iter().skip(1) {
        validate_form(form)?;
    }
    Ok(())
}

fn validate_form(form: &Expr) -> Result<(), String> {
    let Expr::List(items) = form else {
        return Err("top-level form must be a list".to_owned());
    };
    let Some(head) = atom(items.first()) else {
        return Err("form has no action".to_owned());
    };
    if head == "deny" && atom(items.get(1)) == Some("default") {
        return match items.as_slice() {
            [_, _, Expr::List(message)] if atom(message.first()) == Some("with") => {
                validate_message_tag(message)
            }
            [_, _] => Ok(()),
            _ => Err("malformed deny default rule".to_owned()),
        };
    }
    if !matches!(head, "allow" | "deny") || items.len() < 2 {
        return Err("expected allow or deny rule".to_owned());
    }
    let mut found_op = false;
    let mut found_outbound = false;
    let mut found_filter = false;
    for item in &items[1..] {
        match item {
            Expr::Atom(name) => {
                if !Op::ALL.iter().any(|op| op.as_str() == name) {
                    return Err(format!("unknown operation {name:?}"));
                }
                found_op = true;
                // `network*` includes outbound, so an unfiltered allow of it is
                // a blanket egress grant too.
                found_outbound |=
                    name == "network-outbound" || (head == "allow" && name == "network*");
            }
            Expr::List(filter) => {
                if atom(filter.first()) == Some("with") {
                    validate_message_tag(filter)?;
                } else {
                    validate_filter(filter)?;
                    found_filter = true;
                }
            }
            Expr::String(_) | Expr::Regex(_) => {
                return Err("bare string in rule".to_owned());
            }
        }
    }
    if !found_op {
        return Err("rule has no operations".to_owned());
    }
    if !found_filter && found_outbound {
        return Err("bare network-outbound or network* is forbidden".to_owned());
    }
    Ok(())
}

fn validate_filter(items: &[Expr]) -> Result<(), String> {
    let Some(head) = atom(items.first()) else {
        return Err("filter has no name".to_owned());
    };
    const FILTERS: &[&str] = &[
        "literal",
        "subpath",
        "regex",
        "param",
        "remote",
        "local",
        "path",
        "global-name",
        "global-name-regex",
        "sysctl-name",
        "sysctl-name-prefix",
        "iokit-user-client-class",
        "socket-domain",
        "preference-domain",
        "target",
        "require-all",
        "extension",
    ];
    if !FILTERS.contains(&head) {
        return Err(format!("unknown filter {head:?}"));
    }
    if matches!(head, "remote" | "local") && atom(items.get(1)) == Some("ip") {
        if items.len() != 3
            || !matches!(items.get(2), Some(Expr::String(value)) if valid_ip_host(value))
        {
            return Err("invalid IP filter".to_owned());
        }
        return Ok(());
    }
    if matches!(head, "remote" | "local") && atom(items.get(1)) == Some("unix-socket") {
        // Same shape the writer emits: exactly one nested path filter.
        let nested = items
            .get(2)
            .and_then(list)
            .filter(|nested| {
                items.len() == 3
                    && matches!(atom(nested.first()), Some("literal" | "subpath" | "param"))
            })
            .ok_or_else(|| "invalid unix-socket filter".to_owned())?;
        return validate_filter(nested);
    }
    if matches!(head, "remote" | "local") {
        return Err(format!("malformed {head} filter"));
    }
    if head == "socket-domain" {
        return if items.len() == 2
            && matches!(atom(items.get(1)), Some("AF_INET" | "AF_INET6" | "AF_UNIX"))
        {
            Ok(())
        } else {
            Err("invalid socket-domain filter".to_owned())
        };
    }
    if head == "target" {
        return if items.len() == 2 && atom(items.get(1)) == Some("same-sandbox") {
            Ok(())
        } else {
            Err("invalid target filter".to_owned())
        };
    }
    if head == "path" {
        if items.len() != 2 {
            return Err("malformed path filter".to_owned());
        }
        let nested = items
            .get(1)
            .and_then(list)
            .ok_or_else(|| "malformed path filter".to_owned())?;
        if !matches!(atom(nested.first()), Some("literal" | "subpath" | "param")) {
            return Err("invalid path filter".to_owned());
        }
        return validate_filter(nested);
    }
    if head == "require-all" {
        if items.len() < 2 {
            return Err("invalid require-all filter".to_owned());
        }
        for item in &items[1..] {
            let nested = list(item).ok_or_else(|| "invalid require-all filter".to_owned())?;
            validate_filter(nested)?;
        }
        return Ok(());
    }
    for value in &items[1..] {
        match value {
            Expr::List(child) => validate_filter(child)?,
            Expr::Atom(name) if !matches!(head, "target" | "socket-domain" | "extension") => {
                return Err(format!("unexpected atom {name:?} in filter"));
            }
            Expr::Atom(_) | Expr::String(_) | Expr::Regex(_) => {}
        }
    }
    if matches!(
        head,
        "literal"
            | "subpath"
            | "regex"
            | "param"
            | "global-name"
            | "global-name-regex"
            | "sysctl-name"
            | "sysctl-name-prefix"
            | "iokit-user-client-class"
            | "preference-domain"
            | "extension"
    ) {
        let value = items.get(1);
        let valid_value = if head == "regex" {
            matches!(value, Some(Expr::String(_) | Expr::Regex(_)))
        } else {
            matches!(value, Some(Expr::String(_)))
        };
        if items.len() != 2 || !valid_value {
            return Err(format!("malformed {head} filter"));
        }
    }
    Ok(())
}

fn validate_message_tag(items: &[Expr]) -> Result<(), String> {
    if items.len() == 3
        && atom(items.get(1)) == Some("message")
        && matches!(items.get(2), Some(Expr::String(_)))
    {
        Ok(())
    } else {
        Err("invalid with-message metadata".to_owned())
    }
}

fn valid_ip_host(value: &str) -> bool {
    matches!(value, "*:*" | "localhost:*")
        || value
            .strip_prefix("localhost:")
            .is_some_and(|port| port.parse::<u16>().is_ok())
}

fn atom(expr: Option<&Expr>) -> Option<&str> {
    match expr {
        Some(Expr::Atom(value)) => Some(value),
        _ => None,
    }
}

fn list(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::List(items) => Some(items),
        _ => None,
    }
}

struct Parser<'a> {
    input: &'a str,
    offset: usize,
}

impl Parser<'_> {
    fn parse_all(mut self) -> Result<Vec<Expr>, String> {
        let mut forms = Vec::new();
        loop {
            self.space_and_comments();
            if self.offset == self.input.len() {
                return Ok(forms);
            }
            forms.push(self.expression()?);
        }
    }

    fn expression(&mut self) -> Result<Expr, String> {
        self.space_and_comments();
        match self.peek() {
            Some('(') => self.list(),
            Some('"') => self.string().map(Expr::String),
            Some('#') => self.regex_string().map(Expr::Regex),
            Some(')') => Err("unexpected closing parenthesis".to_owned()),
            Some(_) => self.atom().map(Expr::Atom),
            None => Err("unexpected end of input".to_owned()),
        }
    }

    fn list(&mut self) -> Result<Expr, String> {
        self.offset += 1;
        let mut items = Vec::new();
        loop {
            self.space_and_comments();
            match self.peek() {
                Some(')') => {
                    self.offset += 1;
                    return Ok(Expr::List(items));
                }
                None => return Err("unclosed parenthesis".to_owned()),
                _ => items.push(self.expression()?),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.offset += 1;
        let mut result = String::new();
        while let Some(ch) = self.next() {
            match ch {
                '"' => return Ok(result),
                '\\' => match self.next() {
                    Some('"') => result.push('"'),
                    Some('\\') => result.push('\\'),
                    _ => return Err("invalid string escape".to_owned()),
                },
                ch if ch.is_control() => return Err("control character in string".to_owned()),
                ch => result.push(ch),
            }
        }
        Err("unterminated string".to_owned())
    }

    fn regex_string(&mut self) -> Result<String, String> {
        if !self.input[self.offset..].starts_with("#\"") {
            return Err("invalid regex string".to_owned());
        }
        self.offset += 2;
        let mut result = String::new();
        while let Some(ch) = self.next() {
            match ch {
                '"' => return Ok(result),
                ch if ch.is_control() => return Err("control character in regex".to_owned()),
                ch => result.push(ch),
            }
        }
        Err("unterminated regex string".to_owned())
    }

    fn atom(&mut self) -> Result<String, String> {
        let start = self.offset;
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() || matches!(ch, '(' | ')' | ';') {
                break;
            }
            self.offset += ch.len_utf8();
        }
        if start == self.offset {
            return Err("expected atom".to_owned());
        }
        Ok(self.input[start..self.offset].to_owned())
    }

    fn space_and_comments(&mut self) {
        loop {
            while let Some(ch) = self.peek().filter(|ch| ch.is_whitespace()) {
                self.offset += ch.len_utf8();
            }
            if self.peek() == Some(';') {
                while let Some(ch) = self.peek().filter(|ch| *ch != '\n') {
                    self.offset += ch.len_utf8();
                }
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.input[self.offset..].chars().next()
    }
    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.offset += ch.len_utf8();
        Some(ch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lint_accepts_complete_plugin_profile() {
        let profile = crate::seatbelt_sbpl::Profile::default();
        assert!(lint(&crate::seatbelt_sbpl::render(&profile).unwrap()).is_ok());
    }

    #[test]
    fn lint_rejects_malformed_forms_and_strings() {
        for input in [
            "(version 1",
            "(version 1)\n(allow file-read*",
            "(version 1)\n(allow file-read* (literal \"x))",
            "(version 1)\n(allow file-read* (literal \"a\\qb\"))",
        ] {
            assert!(lint(input).is_err(), "{input}");
        }
    }

    #[test]
    fn lint_rejects_unknown_operations_invalid_ip_and_bare_outbound() {
        for rule in [
            "(allow imaginary-op)",
            "(allow network-outbound)",
            "(allow network-outbound (remote ip \"example:443\"))",
            "(allow network-outbound (remote ip \"localhost:999999\"))",
            // A message tag is not a destination filter.
            "(allow network-outbound (with message \"thegn:run-1\"))",
            // A metadata tag nested as a predicate does not restrict egress.
            "(allow network-outbound (require-all (with message \"thegn:run-1\")))",
            // `network*` includes outbound.
            "(allow network*)",
            "(allow network* (with message \"thegn:run-1\"))",
            // A rule must name at least one operation.
            "(allow (subpath \"/tmp\"))",
        ] {
            assert!(lint(&format!("(version 1)\n{rule}")).is_err(), "{rule}");
        }
    }

    #[test]
    fn lint_rejects_trailing_items_after_deny_default() {
        for rule in [
            "(deny default (with mesage \"x\"))",
            "(deny default file-write* (bogus))",
            "(deny default (with message \"x\") file-read*)",
            "(deny default (with message #\"x\"))",
        ] {
            assert!(lint(&format!("(version 1)\n{rule}")).is_err(), "{rule}");
        }
        assert!(lint("(version 1)\n(deny default (with message \"x\"))").is_ok());
    }

    #[test]
    fn lint_unix_socket_filter_matches_the_writer_shape() {
        use crate::seatbelt_sbpl::{Action, Filter, Op, Profile, Rule, render};
        let profile = Profile {
            rules: vec![Rule {
                action: Action::Allow,
                ops: vec![Op::NetworkOutbound],
                filters: vec![Filter::RemoteUnixSocket(Box::new(Filter::Subpath(
                    "/tmp/agent.sock".to_owned(),
                )))],
                tagged: false,
            }],
            ..Profile::default()
        };
        assert!(lint(&render(&profile).unwrap()).is_ok());
        for rule in [
            // The writer refuses a non-path filter inside unix-socket.
            "(allow network-outbound (remote unix-socket (remote ip \"*:*\")))",
            "(allow network-outbound (remote unix-socket (socket-domain AF_INET)))",
            // Trailing items are malformed, not ignored.
            "(allow network-outbound (remote unix-socket (subpath \"/a\") (bogus)))",
            "(allow network-outbound (remote unix-socket (subpath \"/a\") \"x\"))",
        ] {
            assert!(lint(&format!("(version 1)\n{rule}")).is_err(), "{rule}");
        }
    }

    #[test]
    fn lint_accepts_regex_literals_for_regex_filters() {
        assert!(lint("(version 1)\n(allow file-read* (regex #\".*\\\\.txt\"))").is_ok());
    }

    #[test]
    fn lint_accepts_ip_filters_and_balanced_ordered_rules() {
        let input = "(version 1)\n(deny default)\n(allow file-read* (subpath \"/a\"))\n(allow network-outbound (remote ip \"localhost:443\"))\n";
        assert!(lint(input).is_ok());
        assert!(lint(
            "(version 1)\n(allow network-outbound (remote ip \"localhost:443\") (with message \"tag\"))\n"
        )
        .is_ok());
        // A blanket deny of the network wildcard is still fine.
        assert!(lint("(version 1)\n(deny network* (with message \"t\"))\n").is_ok());
        let read = input.find("(allow file-read*").unwrap();
        let outbound = input.find("(allow network-outbound").unwrap();
        assert!(read < outbound);
        assert_eq!(
            input.chars().filter(|ch| *ch == '(').count(),
            input.chars().filter(|ch| *ch == ')').count()
        );
    }
}
