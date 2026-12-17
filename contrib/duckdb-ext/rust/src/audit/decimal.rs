use super::Result;
use loom_ffi::plan::NUMERIC_URN;
use substrait_prost::expression::literal;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Decimal {
    pub precision: i32,
    pub scale: i32,
}

impl Decimal {
    pub(super) fn parse(name: &str) -> Option<Self> {
        let (p, s) = name
            .strip_prefix("DECIMAL(")?
            .strip_suffix(')')?
            .split_once(',')?;
        // Accept only the canonical DuckDB spelling, including the scale.
        let number = |text: &str| {
            let n = text.parse::<i32>().ok()?;
            (n.to_string() == text).then_some(n)
        };
        let precision = number(p)?;
        let scale = number(s)?;
        ((1..=38).contains(&precision) && (0..=precision).contains(&scale))
            .then_some(Self { precision, scale })
    }

    pub(super) fn literal(self, value: &str) -> Option<literal::Decimal> {
        let magnitude = value.strip_prefix('-').unwrap_or(value);
        let (whole, fraction) = if self.scale == 0 {
            (magnitude, "")
        } else {
            magnitude.split_once('.')?
        };
        if whole.is_empty()
            || (whole != "0" && whole.len() > (self.precision - self.scale) as usize)
            || fraction.len() != self.scale as usize
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        // At most 38 significant decimal digits, without a floating-point step.
        let unscaled = value.replace('.', "").parse::<i128>().ok()?;
        Some(literal::Decimal {
            value: unscaled.to_le_bytes().to_vec(),
            precision: self.precision,
            scale: self.scale,
        })
    }

    // Substrait 0.110 arithmetic_decimal has one carry digit even for
    // multiplication. DuckDB may already have widened an operand to its
    // result width at bind time, and can cap the result at 18 digits.
    pub(super) fn intermediate(
        self,
        rhs: Self,
        multiply: bool,
        bound: Self,
        bound_casts: [bool; 2],
    ) -> Result<(Self, &'static str)> {
        let (digits, scale) = if multiply {
            (self.precision + rhs.precision, self.scale + rhs.scale)
        } else {
            let scale = self.scale.max(rhs.scale);
            (
                scale + (self.precision - self.scale).max(rhs.precision - rhs.scale),
                scale,
            )
        };
        if scale > 38 {
            return Err(c"unsupported widened decimal intermediate");
        }
        let library = if digits + 1 > 38 && scale > 6 {
            // Standard Substrait would borrow fractional digits here.
            // DuckDB preserves the scale and checks overflow instead.
            if !multiply {
                return Err(c"unsupported widened decimal intermediate");
            }
            NUMERIC_URN
        } else {
            "arithmetic_decimal"
        };
        let precision = (digits + 1).min(38);
        let max_input = self.precision.max(rhs.precision);
        let mut width = if multiply { digits.min(38) } else { precision };
        if max_input <= 18 && (!multiply || scale < 18) {
            width = width.min(18);
        }
        // An implicit cast can hide the original argument precision. A
        // plain column of the same width cannot explain a narrower result.
        let widened = bound.precision == max_input
            && (self.precision != max_input || bound_casts[0])
            && (rhs.precision != max_input || bound_casts[1]);
        if bound.scale != scale || (bound.precision != width && !widened) {
            return Err(c"bound decimal result type mismatch");
        }
        Ok((Self { precision, scale }, library))
    }
}
