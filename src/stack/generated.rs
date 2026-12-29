//! Read caller-generated Terragrunt values as data in a fixed checkout.

use std::io::{self, Error, ErrorKind};

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use hcl::expr::{ObjectKey, Operation, UnaryOperator};
use hcl::{Expression, Value};

pub(crate) struct Generated {
    pub root: Utf8PathBuf,
    pub base: Option<Utf8PathBuf>,
}

impl Generated {
    pub fn check(&self, path: &Utf8Path) -> io::Result<()> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| Error::other("path outside checkout, regenerate values in place"))?;
        let mut current = self.root.clone();
        for part in relative.components() {
            if !matches!(part, Utf8Component::Normal(_)) || part.as_str().eq_ignore_ascii_case(".git") {
                return Err(Error::other("unsafe checkout path"));
            }
            current.push(part);
            match current.symlink_metadata() {
                Ok(metadata) if metadata.is_symlink() => return Err(Error::other("symlink in checkout path")),
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    pub fn read(&self, dir: &Utf8Path, required: bool) -> io::Result<Value> {
        let file = dir.join("terragrunt.values.hcl");
        self.check(&file)?;
        match file.metadata() {
            Err(err) if err.kind() == ErrorKind::NotFound && !required => return Ok(super::empty_object()),
            Ok(metadata) if metadata.is_file() => {}
            _ => return Err(Error::other("missing or invalid terragrunt.values.hcl")),
        }
        let text = std::fs::read_to_string(file)?;
        // Do not surface parser diagnostics containing values in CI logs.
        let values =
            parse(&text).ok_or_else(|| Error::other("expected literal attributes in terragrunt.values.hcl"))?;
        if !required && values != super::empty_object() {
            return Err(Error::other("unexpected generated values for a declaration without values"));
        }
        Ok(values)
    }
}

fn parse(text: &str) -> Option<Value> {
    let body = text.parse::<hcl::Body>().ok()?;
    if body.blocks().next().is_some() {
        return None;
    }
    let mut values = hcl::Map::new();
    for attr in body.attributes() {
        values.insert(attr.key().to_owned(), literal(attr.expr())?);
    }
    Some(Value::Object(values))
}

// No evaluation context, function dispatch, string substitution or reparsing.
pub(crate) fn literal(expr: &Expression) -> Option<Value> {
    match expr {
        Expression::Null | Expression::Number(_) | Expression::Bool(_) | Expression::String(_) => {
            Some(expr.clone().into())
        }
        Expression::Operation(op) => match &**op {
            Operation::Unary(unary) if unary.operator == UnaryOperator::Neg => match unary.expr {
                Expression::Number(n) => Some(Value::Number(-n)),
                _ => None,
            },
            _ => None,
        },
        Expression::Array(items) => Some(Value::Array(items.iter().map(literal).collect::<Option<_>>()?)),
        Expression::Object(items) => {
            let mut values = hcl::Map::new();
            for (key, value) in items {
                let key = match key {
                    ObjectKey::Identifier(id) => id.to_string(),
                    ObjectKey::Expression(Expression::String(s)) => s.clone(),
                    _ => return None,
                };
                if values.insert(key, literal(value)?).is_some() {
                    return None;
                }
            }
            Some(Value::Object(values))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_interpolation_and_shell_syntax_remain_literal() {
        let value = parse(
            r#"data = {
  label = "$${get_repo_root()}/$(echo example)"
  "items" = [true, null, -2, 1.5]
}"#,
        )
        .unwrap();
        let data = value.as_object().unwrap()["data"].as_object().unwrap();
        assert_eq!(data["label"].as_str(), Some("${get_repo_root()}/$(echo example)"));
        assert_eq!(data["items"].as_array().unwrap()[2], Value::from(-2));
    }
}
