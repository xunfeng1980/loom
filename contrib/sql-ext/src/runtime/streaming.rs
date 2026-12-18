//! Incremental interpreter for one input, row-local expressions and an
//! optional global aggregate. State belongs to a session, never a read.
use super::*;
use crate::distribution::{StreamEnd, StreamOptions};
use loom_substrait_scan::record::{RecordStream, Value};

pub(crate) struct WindowOutput {
    pub(crate) window_id: u64,
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) rows: Vec<Vec<Cell>>,
}

type Output<'a> = dyn FnMut(WindowOutput) -> Result<()> + 'a;

struct Aggregate<'a> {
    measures: Vec<Measure<'a>>,
    states: Vec<State>,
    mapping: &'a [i32],
}

impl<'a> Aggregate<'a> {
    fn new(q: &'a Query, a: &'a pb::AggregateRel) -> Result<Self> {
        ensure!(
            a.grouping_expressions.is_empty(),
            "streaming does not support GROUP BY"
        );
        let measures = a
            .measures
            .iter()
            .map(|m| {
                let f = m.measure.as_ref().context("missing measure")?;
                Ok(Measure {
                    op: q.op(f.function_reference)?,
                    expr: f.arguments.first().map(argument).transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            states: vec![
                State {
                    value: Null,
                    count: 0
                };
                measures.len()
            ],
            measures,
            mapping: mapping(a)?,
        })
    }

    fn update(&mut self, q: &Query, row: &[Cell], steps_left: &mut usize) -> Result<()> {
        *steps_left = steps_left.checked_sub(1).context("step budget exceeded")?;
        for (state, m) in self.states.iter_mut().zip(&self.measures) {
            let value = match m.expr {
                Some(x) => eval_charged(q, x, row, steps_left)?,
                None => Bool(true),
            };
            state.add(m, value)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Vec<Cell>> {
        let cells = self
            .states
            .iter_mut()
            .zip(&self.measures)
            .map(|(s, m)| {
                std::mem::replace(
                    s,
                    State {
                        value: Null,
                        count: 0,
                    },
                )
                .finish(m)
            })
            .collect::<Result<Vec<_>>>()?;
        self.mapping
            .iter()
            .map(|&i| {
                cells
                    .get(i as usize)
                    .cloned()
                    .context("bad aggregate mapping")
            })
            .collect()
    }
}

fn eval_charged(q: &Query, x: &Expression, row: &[Cell], steps_left: &mut usize) -> Result<Cell> {
    *steps_left = steps_left
        .checked_sub(expression_steps(x)?)
        .context("step budget exceeded")?;
    q.eval(x, row)
}

enum Stage<'a> {
    Filter(&'a Expression),
    Project(&'a [Expression], Vec<Cell>),
}

struct Pipeline<'a> {
    query: &'a Query<'static>,
    stages: Vec<Stage<'a>>,
    aggregate: Option<Aggregate<'a>>,
    steps_left: usize,
    row_cost: usize,
    cells_left: usize,
    bytes_left: usize,
    window: Option<usize>,
    in_window: usize,
    any_rows: bool,
    source_rows: u64,
    window_id: u64,
    window_first: u64,
    output: Vec<Vec<Cell>>,
}

impl<'a> Pipeline<'a> {
    fn new(
        q: &'a Query<'static>,
        limits: &Limits,
        options: &StreamOptions,
        cost: (usize, usize),
    ) -> Result<Self> {
        let mut rel = child(q.checked.root().input.as_ref())?;
        let mut stages = Vec::new();
        let mut aggregate = None;
        if let Some(R::Aggregate(a)) = &rel.rel_type {
            aggregate = Some(Aggregate::new(q, a)?);
            rel = child(a.input.as_deref())?;
        }
        loop {
            match rel.rel_type.as_ref().context("missing relation")? {
                R::Read(r) if matches!(r.read_type, Some(ReadType::ExtensionTable(_))) => break,
                R::Filter(f) => {
                    stages.push(Stage::Filter(f.condition.as_deref().context("missing filter")?));
                    rel=child(f.input.as_deref())?;
                }
                R::Project(p) => {
                    stages.push(Stage::Project(&p.expressions, Vec::with_capacity(p.expressions.len())));
                    rel=child(p.input.as_deref())?;
                }
                _ => bail!("streaming requires a single input, filters, projections and an optional global aggregate"),
            }
        }
        stages.reverse();
        Ok(Self {
            query: q,
            stages,
            aggregate,
            steps_left: limits
                .max_steps
                .checked_sub(cost.0)
                .context("step budget exceeded")?,
            row_cost: cost.1,
            cells_left: limits.max_cells,
            bytes_left: limits.max_bytes,
            window: options.window_rows,
            in_window: 0,
            any_rows: false,
            source_rows: 0,
            window_id: 0,
            window_first: 0,
            output: Vec::new(),
        })
    }

    fn store(&mut self, cells: Vec<Cell>) -> Result<()> {
        self.cells_left = self
            .cells_left
            .checked_sub(cells.len())
            .context("result cell budget exceeded")?;
        self.bytes_left = self
            .bytes_left
            .checked_sub(row_cost(&cells))
            .context("materialization byte budget exceeded")?;
        self.output.push(cells);
        Ok(())
    }

    fn process(&mut self, input: &[Cell]) -> Result<()> {
        let mut row = input;
        for stage in &mut self.stages {
            match stage {
                Stage::Filter(test) => {
                    self.steps_left = self
                        .steps_left
                        .checked_sub(1)
                        .context("step budget exceeded")?;
                    if eval_charged(self.query, test, row, &mut self.steps_left)? != Bool(true) {
                        return Ok(());
                    }
                }
                Stage::Project(exprs, buf) => {
                    self.steps_left = self
                        .steps_left
                        .checked_sub(1)
                        .context("step budget exceeded")?;
                    buf.clear();
                    for x in *exprs {
                        buf.push(eval_charged(self.query, x, row, &mut self.steps_left)?);
                    }
                    row = buf;
                }
            }
        }
        if let Some(a) = &mut self.aggregate {
            a.update(self.query, row, &mut self.steps_left)
        } else {
            let owned = row.to_vec();
            self.store(owned)
        }
    }

    fn row(&mut self, cells: &[Cell], emit: &mut Output<'_>) -> Result<()> {
        self.steps_left = self
            .steps_left
            .checked_sub(self.row_cost)
            .context("step budget exceeded")?;
        self.process(cells)?;
        self.any_rows = true;
        self.source_rows += 1;
        self.in_window += 1;
        if Some(self.in_window) == self.window {
            self.flush(emit)?;
        }
        Ok(())
    }

    fn flush(&mut self, emit: &mut Output<'_>) -> Result<()> {
        if let Some(a) = &mut self.aggregate {
            self.steps_left = self
                .steps_left
                .checked_sub(1)
                .context("step budget exceeded")?;
            let row = a.finish()?;
            self.store(row)?;
        }
        self.in_window = 0;
        let output = WindowOutput {
            window_id: self.window_id,
            first: self.window_first,
            last: self.source_rows,
            rows: std::mem::take(&mut self.output),
        };
        self.window_id += 1;
        self.window_first = self.source_rows;
        emit(output)
    }
}

struct Fold<'a> {
    input: &'a program::Input,
    previous: Option<i32>,
    partial: Vec<u8>,
    stack: Vec<i32>,
}
impl Fold<'_> {
    fn push(&mut self, mut data: &[u8], p: &mut Pipeline, emit: &mut Output<'_>) -> Result<()> {
        let (head, stride) = self.input.widths();
        let (first, next) = self.input.instructions();
        while !data.is_empty() {
            let (width, ops) = if self.previous.is_some() {
                (stride, next)
            } else {
                (head, first)
            };
            let mut record = if self.partial.is_empty() && data.len() >= width {
                data.split_off(..width).context("missing input row")?
            } else {
                let n = (width - self.partial.len()).min(data.len());
                self.partial.extend_from_slice(&data[..n]);
                data = &data[n..];
                if self.partial.len() < width {
                    break;
                }
                self.partial.as_slice()
            };
            self.stack.clear();
            let value = decode_value(
                ops,
                &mut record,
                self.previous.unwrap_or(0),
                &mut self.stack,
            )?;
            ensure!(record.is_empty(), "trailing input bytes");
            self.partial.clear();
            self.previous = Some(value);
            p.row(&[Int(i64::from(value))], emit)?;
        }
        Ok(())
    }
}

enum Source<'a> {
    Fold(Fold<'a>),
    Records(Box<RecordStream<'a>>, Vec<Cell>),
}

pub(crate) struct Interpreter<'a> {
    input: Source<'a>,
    pipeline: Pipeline<'a>,
}

fn record_row(
    values: &[Value],
    row: &mut Vec<Cell>,
    pipeline: &mut Pipeline,
    emit: &mut Output<'_>,
) -> Result<(), String> {
    record_cells(values, row)?;
    pipeline.row(row, emit).map_err(|err| err.to_string())
}

impl<'a> Interpreter<'a> {
    pub(crate) fn supported(q: &'a Query<'static>, d: &Decoder) -> bool {
        if matches!(d,Decoder::Record(input) if !input.supports_streaming()) {
            return false;
        }
        Pipeline::new(q, &Limits::default(), &StreamOptions::default(), (0, 1)).is_ok()
    }

    pub(crate) fn new(
        q: &'a Query<'static>,
        decoder: &'a Decoder,
        limits: &Limits,
        options: &StreamOptions,
    ) -> Result<Self> {
        let (input, cost) = match decoder {
            Decoder::Fold(input) => {
                let (first, next) = input.widths();
                ensure!(
                    first.max(next) <= options.max_record_bytes,
                    "stream record byte limit exceeded"
                );
                (
                    Source::Fold(Fold {
                        input,
                        previous: None,
                        partial: Vec::new(),
                        stack: Vec::with_capacity(program::MAX_OPS),
                    }),
                    (0, 1),
                )
            }
            Decoder::Record(d) => {
                let stream = d
                    .stream(options.max_record_bytes, limits.max_bytes)
                    .map_err(anyhow::Error::msg)?;
                (
                    Source::Records(Box::new(stream), Vec::with_capacity(d.columns().len())),
                    d.step_cost(),
                )
            }
        };
        Ok(Self {
            input,
            pipeline: Pipeline::new(q, limits, options, cost)?,
        })
    }

    pub(crate) fn push(&mut self, data: &[u8], emit: &mut Output<'_>) -> Result<()> {
        let p = &mut self.pipeline;
        match &mut self.input {
            Source::Fold(f) => f.push(data, p, emit),
            Source::Records(r, row) => r
                .push(data, |values| record_row(values, row, p, emit))
                .map_err(anyhow::Error::msg),
        }
    }

    pub(crate) fn finish(mut self, emit: &mut Output<'_>) -> Result<StreamEnd> {
        let p = &mut self.pipeline;
        match self.input {
            Source::Fold(f) => ensure!(
                f.previous.is_some() && f.partial.is_empty(),
                "incomplete input row"
            ),
            Source::Records(r, mut row) => r
                .finish(|values| record_row(values, &mut row, p, emit))
                .map_err(anyhow::Error::msg)?,
        }
        // An exact window boundary has already emitted its last result.
        if p.in_window != 0 || !p.any_rows {
            p.flush(emit)?;
        }
        Ok(StreamEnd {
            window_count: p.window_id,
            source_rows: p.source_rows,
        })
    }
}
