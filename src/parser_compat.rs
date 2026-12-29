//! Preserve Terragrunt's last-value semantics for repeated literal object keys.

use hcl::edit::expr::{Object, ObjectKey};
use hcl::edit::structure::Body;
use hcl::edit::visit_mut::{self, VisitMut};

use crate::parser::ParseError;

// hcl-edit rejects duplicates before exposing the syntax tree. Temporarily
// distinguish only the keys it identifies, then restore them in their own
// objects. Never rewrite a value, a block attribute or a generated values file.
const MARKER: &str = "__terragrunt_dag_duplicate_";
const MAX_RETRIES: usize = 32;

pub(crate) fn parse(text: &str) -> Result<Body, ParseError> {
    let mut input = std::borrow::Cow::Borrowed(text);
    let mut duplicates = 0;
    loop {
        match input.parse::<Body>() {
            Ok(mut body) => {
                if duplicates > 0 {
                    let mut restore = Restore(0);
                    restore.visit_body_mut(&mut body);
                    if restore.0 != duplicates {
                        return Err(ParseError::HclError("unsupported duplicate object key".into()));
                    }
                }
                return Ok(body);
            }
            Err(err) => {
                let offset = err.location().offset();
                if duplicates >= MAX_RETRIES
                    || !err.message().ends_with("found redefined object key")
                    || text.contains(MARKER)
                    || !input.is_char_boundary(offset)
                {
                    return Err(ParseError::HclError(format!("line {}: {}", err.location().line(), err.message())));
                }
                let quoted = input[offset..].starts_with('"');
                input.to_mut().insert_str(offset + usize::from(quoted), &format!("{MARKER}{duplicates}_"));
                duplicates += 1;
            }
        }
    }
}

struct Restore(usize);

fn literal(key: &ObjectKey) -> Option<&str> {
    match key {
        ObjectKey::Ident(id) => Some(id.as_str()),
        ObjectKey::Expression(expr) => expr.as_str(),
    }
}

impl VisitMut for Restore {
    fn visit_object_mut(&mut self, object: &mut Object) {
        visit_mut::visit_object_mut(self, object);
        let mut replacements = Vec::new();
        for (key, _) in object.iter() {
            if let Some((_, name)) = literal(key).and_then(|s| s.strip_prefix(MARKER)).and_then(|s| s.split_once('_'))
                && let Some((original, _)) =
                    object.iter().find(|(k, _)| literal(k) == Some(name) && k.is_ident() == key.is_ident())
            {
                replacements.push((original.clone(), key.clone()));
            }
        }
        for (original, duplicate) in replacements {
            if let Some(value) = object.remove(&duplicate) {
                object.insert(original, value);
                self.0 += 1;
            }
        }
    }
}
