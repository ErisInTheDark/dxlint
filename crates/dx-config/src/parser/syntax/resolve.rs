//! Forward token references resolve inside their declared parser namespace;
//! any other name must be one of its productions.

use std::collections::HashSet;

use dx_pattern::syntax::{Definition, Expr, TokenMatch};

pub(super) fn resolve(definition: &mut Definition) -> Result<(), String> {
    let tokens: Vec<_> = definition.tokens.iter().map(|token| token.name.clone()).collect();
    let kinds: Vec<_> = definition.nodes.iter().map(|node| node.name.clone()).collect();
    let names: HashSet<_> = definition.productions.iter().map(|production| production.name.clone()).collect();
    for production in &mut definition.productions {
        expression(&mut production.body, &tokens, &names)?;
        if kinds.contains(&production.name)
            && !matches!(&production.body, Expr::Emit { kind, .. } if kind == &production.name)
        {
            production.body = Expr::Emit {
                kind: production.name.clone(),
                inner: Box::new(std::mem::replace(&mut production.body, Expr::Seq(Vec::new()))),
            };
        }
    }
    Ok(())
}

fn expression(body: &mut Expr, tokens: &[String], names: &HashSet<String>) -> Result<(), String> {
    match body {
        Expr::Call { production, min_binding_power } if tokens.contains(production) => {
            if *min_binding_power != 0 { return Err("a token cannot take binding power".into()); }
            *body = Expr::Token(TokenMatch { token: production.clone(), text: None, emit: None });
        }
        Expr::Call { production, .. } if !names.contains(production) => {
            return Err(format!("unknown production or token `{production}`"));
        }
        Expr::Seq(items) | Expr::Choice(items) => for item in items { expression(item, tokens, names)?; },
        Expr::Repeat { inner, .. } | Expr::Bind { inner, .. } | Expr::Emit { inner, .. } |
        Expr::Context { inner, .. } | Expr::Look { inner, .. } | Expr::Try(inner) | Expr::Discard(inner) | Expr::Text(inner) => expression(inner, tokens, names)?,
        Expr::Recover(recover) => expression(&mut recover.inner, tokens, names)?,
        Expr::Flag { yes, no, .. } => {
            expression(yes, tokens, names)?;
            expression(no, tokens, names)?;
        }
        Expr::Scope { header, body, .. } => {
            expression(header, tokens, names)?;
            expression(body, tokens, names)?;
        }
        Expr::Pratt(precedence) => {
            expression(&mut precedence.atom, tokens, names)?;
            for prefix in &mut precedence.prefix { expression(&mut prefix.operator, tokens, names)?; }
            for row in &mut precedence.rows { expression(&mut row.operator, tokens, names)?; }
        }
        _ => {}
    }
    Ok(())
}
