//! Check depth-first field naming without creating backend identifiers.
use super::*;
pub(super) fn validate(types: &[Type], names: &[String]) -> Result<()> {
    fn visit(types: &[Type], names: &mut std::slice::Iter<'_, String>) -> Result<()> {
        let mut seen = HashSet::new();
        for t in types {
            let name = names.next().ok_or("missing field name in schema")?;
            ident(name)?;
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err("duplicate field name".into());
            }
            nested(t, names)?;
        }
        Ok(())
    }
    fn nested(t: &Type, names: &mut std::slice::Iter<'_, String>) -> Result<()> {
        match t.kind.as_ref().ok_or("missing field type")? {
            ty::Kind::Struct(s) => visit(&s.types, names)?,
            ty::Kind::List(l) => nested(
                l.r#type.as_deref().ok_or("missing list element type")?,
                names,
            )?,
            ty::Kind::Map(m) => {
                nested(m.key.as_deref().ok_or("missing map key type")?, names)?;
                nested(m.value.as_deref().ok_or("missing map value type")?, names)?;
            }
            _ => {}
        }
        Ok(())
    }
    check_width(types.len())?;
    let mut names = names.iter();
    visit(types, &mut names)?;
    if names.len() != 0 {
        return Err("too many field names for schema".into());
    }
    Ok(())
}
