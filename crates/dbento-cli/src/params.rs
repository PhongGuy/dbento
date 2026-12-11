//! `--param` and `--param-null` flags turned into the values a run binds.

use dbento_core::{Engine, ParamError, ParamValue, ParamValues, check_params, placeholders};

/// The flags as values for `sql` on `engine`, or why not, before anything connects. Each `set`
/// entry splits at its first '='; one without '=' or with an empty NAME fails with the fixed
/// text "a --param takes NAME=VALUE", and a `nulls` entry with '=' with "a --param-null takes
/// NAME only"; neither repeats the argument.
pub(crate) fn values(
    engine: Engine,
    sql: &str,
    set: &[String],
    nulls: &[String],
) -> anyhow::Result<ParamValues> {
    let mut values = ParamValues::default();
    if !matches!(engine, Engine::Postgres | Engine::Sqlite) {
        if set.is_empty() && nulls.is_empty() {
            return Ok(values);
        }
        return Err(ParamError::Unsupported { engine }.into());
    }
    let found = placeholders(engine, sql)?;
    // Split every flag first, so a malformed one is reported before any matching.
    let mut given = Vec::with_capacity(set.len() + nulls.len());
    for flag in set {
        match flag.split_once('=') {
            Some((key, value)) if !key.is_empty() => {
                given.push((key, ParamValue::Text(value.to_owned())));
            }
            Some(_) | None => anyhow::bail!("a --param takes NAME=VALUE"),
        }
    }
    // A NAME with '=' is likely NAME=VALUE typed on the wrong flag, so it is never repeated.
    for key in nulls {
        if key.contains('=') {
            anyhow::bail!("a --param-null takes NAME only");
        }
        given.push((key.as_str(), ParamValue::Null));
    }
    // Keys naming nothing are gathered into one error; a second key for one placeholder
    // fails at once, since either value could be the one meant.
    let mut unused = Vec::new();
    for (key, value) in given {
        let Some(p) = found.iter().find(|p| p.matches(key)) else {
            unused.push(key.to_owned());
            continue;
        };
        if values.get(&p.name).is_some() {
            anyhow::bail!("parameter {} is given twice", p.label);
        }
        values.set(p.name.clone(), value);
    }
    if !unused.is_empty() {
        return Err(ParamError::Unused { names: unused }.into());
    }
    check_params(engine, sql, &values)?;
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_empty_name_is_malformed_and_the_value_may_be_empty() {
        let err = values(Engine::Sqlite, "SELECT :a", &flags(&["=x"]), &[]).unwrap_err();
        assert_eq!(err.to_string(), "a --param takes NAME=VALUE", "empty name");
        let got = values(Engine::Sqlite, "SELECT :a", &flags(&["a="]), &[]).unwrap();
        assert_eq!(got.iter().count(), 1, "one value bound");
    }

    #[test]
    fn a_null_and_a_value_for_one_parameter_are_given_twice() {
        let err = values(
            Engine::Postgres,
            "SELECT $1",
            &flags(&["1=a"]),
            &flags(&["$1"]),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "parameter $1 is given twice", "twice");
    }
}
