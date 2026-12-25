//! A minimal int8 TFLite interpreter for streaming microWakeWord models.
//!
//! Only what those models use: CONV_2D, DEPTHWISE_CONV_2D, FULLY_CONNECTED, CONCATENATION,
//! STRIDED_SLICE, SPLIT_V, RESHAPE, LOGISTIC, QUANTIZE and resource variables (VAR_HANDLE,
//! READ_VARIABLE, ASSIGN_VARIABLE, CALL_ONCE for their initial values). Arithmetic follows the
//! TFLite reference kernels (fixed-point requantization with double rounding), so scores match
//! the stock interpreter. The flatbuffer is read directly (schema field numbers from
//! `tensorflow/lite/schema/schema.fbs`).

use std::collections::HashMap;

// ---------------------------------------------------------------- flatbuffer reading

#[derive(Clone, Copy)]
struct Table<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn u32_at(b: &[u8], p: usize) -> Result<u32, String> {
    b.get(p..p + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| "flatbuffer: out of bounds".into())
}
fn u16_at(b: &[u8], p: usize) -> Result<u16, String> {
    b.get(p..p + 2)
        .map(|s| u16::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| "flatbuffer: out of bounds".into())
}

impl<'a> Table<'a> {
    fn root(buf: &'a [u8]) -> Result<Table<'a>, String> {
        Ok(Table {
            buf,
            pos: u32_at(buf, 0)? as usize,
        })
    }
    /// Absolute position of field `i`, if present.
    fn field(&self, i: usize) -> Result<Option<usize>, String> {
        let vt = (self.pos as i64 - u32_at(self.buf, self.pos)? as i32 as i64) as usize;
        let vt_len = u16_at(self.buf, vt)? as usize;
        let slot = 4 + 2 * i;
        if slot + 2 > vt_len {
            return Ok(None);
        }
        let off = u16_at(self.buf, vt + slot)? as usize;
        Ok((off != 0).then_some(self.pos + off))
    }
    fn scalar<T: Copy + Default>(
        &self,
        i: usize,
        read: fn(&[u8]) -> T,
        size: usize,
    ) -> Result<T, String> {
        match self.field(i)? {
            Some(p) => self
                .buf
                .get(p..p + size)
                .map(read)
                .ok_or_else(|| "flatbuffer: out of bounds".into()),
            None => Ok(T::default()),
        }
    }
    fn i32(&self, i: usize) -> Result<i32, String> {
        self.scalar(i, |b| i32::from_le_bytes(b[..4].try_into().unwrap()), 4)
    }
    fn u32(&self, i: usize) -> Result<u32, String> {
        self.scalar(i, |b| u32::from_le_bytes(b[..4].try_into().unwrap()), 4)
    }
    fn u8(&self, i: usize) -> Result<u8, String> {
        self.scalar(i, |b| b[0], 1)
    }
    fn i8(&self, i: usize) -> Result<i8, String> {
        self.scalar(i, |b| b[0] as i8, 1)
    }
    fn indirect(&self, p: usize) -> Result<usize, String> {
        Ok(p + u32_at(self.buf, p)? as usize)
    }
    fn table(&self, i: usize) -> Result<Option<Table<'a>>, String> {
        match self.field(i)? {
            Some(p) => Ok(Some(Table {
                buf: self.buf,
                pos: self.indirect(p)?,
            })),
            None => Ok(None),
        }
    }
    /// (start of elements, count) of vector field `i`.
    fn vector(&self, i: usize) -> Result<(usize, usize), String> {
        match self.field(i)? {
            Some(p) => {
                let v = self.indirect(p)?;
                Ok((v + 4, u32_at(self.buf, v)? as usize))
            }
            None => Ok((0, 0)),
        }
    }
    fn tables(&self, i: usize) -> Result<Vec<Table<'a>>, String> {
        let (s, n) = self.vector(i)?;
        (0..n)
            .map(|k| {
                Ok(Table {
                    buf: self.buf,
                    pos: self.indirect(s + 4 * k)?,
                })
            })
            .collect()
    }
    fn i32s(&self, i: usize) -> Result<Vec<i32>, String> {
        let (s, n) = self.vector(i)?;
        (0..n)
            .map(|k| u32_at(self.buf, s + 4 * k).map(|v| v as i32))
            .collect()
    }
    fn f32s(&self, i: usize) -> Result<Vec<f32>, String> {
        let (s, n) = self.vector(i)?;
        (0..n)
            .map(|k| u32_at(self.buf, s + 4 * k).map(f32::from_bits))
            .collect()
    }
    fn i64s(&self, i: usize) -> Result<Vec<i64>, String> {
        let (s, n) = self.vector(i)?;
        (0..n)
            .map(|k| {
                self.buf
                    .get(s + 8 * k..s + 8 * k + 8)
                    .map(|b| i64::from_le_bytes(b.try_into().unwrap()))
                    .ok_or_else(|| "flatbuffer: out of bounds".to_string())
            })
            .collect()
    }
    fn bytes(&self, i: usize) -> Result<&'a [u8], String> {
        let (s, n) = self.vector(i)?;
        self.buf
            .get(s..s + n)
            .ok_or_else(|| "flatbuffer: out of bounds".into())
    }
    fn string(&self, i: usize) -> Result<String, String> {
        Ok(String::from_utf8_lossy(self.bytes(i)?).into_owned())
    }
}

// ---------------------------------------------------------------- model

const T_FLOAT32: u8 = 0;
const T_INT32: u8 = 2;
const T_UINT8: u8 = 3;
const T_INT8: u8 = 9;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OpKind {
    Concat,
    Conv,
    Depthwise,
    FullyConnected,
    Logistic,
    Reshape,
    StridedSlice,
    SplitV,
    Quantize,
    CallOnce,
    VarHandle,
    ReadVariable,
    AssignVariable,
}

fn op_kind(code: i32) -> Result<OpKind, String> {
    Ok(match code {
        2 => OpKind::Concat,
        3 => OpKind::Conv,
        4 => OpKind::Depthwise,
        9 => OpKind::FullyConnected,
        14 => OpKind::Logistic,
        22 => OpKind::Reshape,
        45 => OpKind::StridedSlice,
        102 => OpKind::SplitV,
        114 => OpKind::Quantize,
        129 => OpKind::CallOnce,
        142 => OpKind::VarHandle,
        143 => OpKind::ReadVariable,
        144 => OpKind::AssignVariable,
        c => return Err(format!("unsupported TFLite op {c}")),
    })
}

#[derive(Clone, Debug, Default)]
pub struct Quant {
    pub scale: Vec<f32>,
    pub zero: Vec<i64>,
}

impl Quant {
    fn s(&self) -> f32 {
        self.scale.first().copied().unwrap_or(1.0)
    }
    fn z(&self) -> i32 {
        self.zero.first().copied().unwrap_or(0) as i32
    }
}

#[derive(Clone, Debug)]
struct TensorInfo {
    shape: Vec<usize>,
    ty: u8,
    quant: Quant,
}

#[derive(Clone, Debug)]
enum Data {
    I8(Vec<i8>),
    U8(Vec<u8>),
    I32(Vec<i32>),
    /// A resource variable handle: index into the variable store.
    Res(usize),
    None,
}

#[derive(Clone, Copy, Default, Debug)]
struct Opts {
    padding_valid: bool,
    stride_w: i32,
    stride_h: i32,
    dilation_w: i32,
    dilation_h: i32,
    depth_multiplier: i32,
    activation: u8,
    axis: i32,
    begin_mask: i32,
    end_mask: i32,
    shrink_mask: i32,
    subgraph: i32,
}

#[derive(Clone, Debug)]
struct Op {
    kind: OpKind,
    inputs: Vec<i32>,
    outputs: Vec<i32>,
    opts: Opts,
    /// VAR_HANDLE shared name.
    var: String,
}

#[derive(Clone, Debug)]
struct Graph {
    tensors: Vec<TensorInfo>,
    consts: Vec<Data>,
    inputs: Vec<i32>,
    outputs: Vec<i32>,
    ops: Vec<Op>,
}

pub struct Interpreter {
    graphs: Vec<Graph>,
    /// Working values of the main graph.
    values: Vec<Data>,
    vars: Vec<Vec<i8>>,
    var_index: HashMap<String, usize>,
    initialized: bool,
}

fn parse(buf: &[u8]) -> Result<Vec<Graph>, String> {
    let model = Table::root(buf)?;
    let codes: Vec<OpKind> = model
        .tables(1)?
        .iter()
        .map(|c| Ok::<i32, String>((c.i8(0)? as i32).max(c.i32(3)?)))
        .map(|c| c.and_then(op_kind))
        .collect::<Result<_, _>>()?;
    let buffers = model.tables(4)?;
    let mut graphs = Vec::new();
    for g in model.tables(2)? {
        let mut tensors = Vec::new();
        let mut consts = Vec::new();
        for t in g.tables(0)? {
            let shape = t.i32s(0)?.into_iter().map(|d| d.max(1) as usize).collect();
            let ty = t.u8(1)?;
            let quant = match t.table(4)? {
                Some(q) => Quant {
                    scale: q.f32s(2)?,
                    zero: q.i64s(3)?,
                },
                None => Quant::default(),
            };
            let data = match buffers.get(t.u32(2)? as usize) {
                Some(b) => b.bytes(0)?,
                None => &[],
            };
            consts.push(if data.is_empty() {
                Data::None
            } else {
                match ty {
                    T_INT8 => Data::I8(data.iter().map(|&b| b as i8).collect()),
                    T_UINT8 => Data::U8(data.to_vec()),
                    T_INT32 => Data::I32(
                        data.as_chunks::<4>()
                            .0
                            .iter()
                            .map(|c| i32::from_le_bytes(*c))
                            .collect(),
                    ),
                    T_FLOAT32 => return Err("float tensors are not supported".into()),
                    _ => Data::None,
                }
            });
            tensors.push(TensorInfo { shape, ty, quant });
        }
        let mut ops = Vec::new();
        for o in g.tables(3)? {
            let kind = *codes.get(o.u32(0)? as usize).ok_or("bad opcode index")?;
            let mut opts = Opts::default();
            let mut var = String::new();
            if let Some(b) = o.table(4)? {
                match kind {
                    OpKind::Conv => {
                        opts.padding_valid = b.i8(0)? == 1;
                        opts.stride_w = b.i32(1)?;
                        opts.stride_h = b.i32(2)?;
                        opts.activation = b.u8(3)?;
                        opts.dilation_w = b.i32(4)?;
                        opts.dilation_h = b.i32(5)?;
                    }
                    OpKind::Depthwise => {
                        opts.padding_valid = b.i8(0)? == 1;
                        opts.stride_w = b.i32(1)?;
                        opts.stride_h = b.i32(2)?;
                        opts.depth_multiplier = b.i32(3)?;
                        opts.activation = b.u8(4)?;
                        opts.dilation_w = b.i32(5)?;
                        opts.dilation_h = b.i32(6)?;
                    }
                    OpKind::FullyConnected => opts.activation = b.u8(0)?,
                    OpKind::Concat => {
                        opts.axis = b.i32(0)?;
                        opts.activation = b.u8(1)?;
                    }
                    OpKind::StridedSlice => {
                        opts.begin_mask = b.i32(0)?;
                        opts.end_mask = b.i32(1)?;
                        opts.shrink_mask = b.i32(4)?;
                    }
                    OpKind::CallOnce => opts.subgraph = b.i32(0)?,
                    OpKind::VarHandle => var = b.string(1)?,
                    _ => {}
                }
            }
            for v in [
                &mut opts.stride_w,
                &mut opts.stride_h,
                &mut opts.dilation_w,
                &mut opts.dilation_h,
                &mut opts.depth_multiplier,
            ] {
                if *v == 0 {
                    *v = 1;
                }
            }
            ops.push(Op {
                kind,
                inputs: o.i32s(1)?,
                outputs: o.i32s(2)?,
                opts,
                var,
            });
        }
        graphs.push(Graph {
            tensors,
            consts,
            inputs: g.i32s(1)?,
            outputs: g.i32s(2)?,
            ops,
        });
    }
    if graphs.is_empty() {
        return Err("no subgraphs".into());
    }
    Ok(graphs)
}

// ---------------------------------------------------------------- arithmetic (TFLite reference)

fn quantize_multiplier(m: f64) -> (i32, i32) {
    if m == 0.0 {
        return (0, 0);
    }
    // frexp: m = q * 2^shift with q in [0.5, 1).
    let mut shift = m.abs().log2().floor() as i32 + 1;
    let mut q = m / 2f64.powi(shift);
    if q.abs() >= 1.0 {
        q /= 2.0;
        shift += 1;
    }
    if q.abs() < 0.5 {
        q *= 2.0;
        shift -= 1;
    }
    let mut fixed = (q * (1i64 << 31) as f64).round() as i64;
    if fixed == 1i64 << 31 {
        fixed /= 2;
        shift += 1;
    }
    if shift < -31 {
        return (0, 0);
    }
    (fixed as i32, shift)
}

fn srdhm(a: i32, b: i32) -> i32 {
    if a == i32::MIN && b == i32::MIN {
        return i32::MAX;
    }
    let ab = a as i64 * b as i64;
    let nudge = if ab >= 0 {
        1i64 << 30
    } else {
        1 - (1i64 << 30)
    };
    ((ab + nudge) / (1i64 << 31)) as i32
}

fn rounding_div_pot(x: i32, exp: i32) -> i32 {
    if exp <= 0 {
        return x;
    }
    let mask = (1i32 << exp) - 1;
    let rem = x & mask;
    let threshold = (mask >> 1) + (x < 0) as i32;
    (x >> exp) + (rem > threshold) as i32
}

fn mbqm(x: i32, mult: i32, shift: i32) -> i32 {
    let left = shift.max(0);
    let right = (-shift).max(0);
    rounding_div_pot(srdhm(x.wrapping_mul(1 << left), mult), right)
}

/// Clamp range for a fused activation on an int8/uint8 output.
fn act_range(act: u8, q: &Quant, lo: i32, hi: i32) -> (i32, i32) {
    let quant = |v: f32| q.z() + (v / q.s()).round() as i32;
    match act {
        1 => (lo.max(quant(0.0)), hi),
        2 => (lo.max(quant(-1.0)), hi.min(quant(1.0))),
        3 => (lo.max(quant(0.0)), hi.min(quant(6.0))),
        _ => (lo, hi),
    }
}

fn strides(shape: &[usize]) -> Vec<usize> {
    let mut s = vec![1; shape.len()];
    for i in (0..shape.len().saturating_sub(1)).rev() {
        s[i] = s[i + 1] * shape[i + 1];
    }
    s
}

// ---------------------------------------------------------------- execution

impl Interpreter {
    pub fn load(buf: &[u8]) -> Result<Interpreter, String> {
        let graphs = parse(buf)?;
        let values = graphs[0].consts.clone();
        let mut it = Interpreter {
            graphs,
            values,
            vars: Vec::new(),
            var_index: HashMap::new(),
            initialized: false,
        };
        it.reset()?;
        Ok(it)
    }

    pub fn input_shape(&self) -> &[usize] {
        &self.graphs[0].tensors[self.graphs[0].inputs[0] as usize].shape
    }
    pub fn input_quant(&self) -> &Quant {
        &self.graphs[0].tensors[self.graphs[0].inputs[0] as usize].quant
    }

    /// Variables back to their initial values (start of a new stream).
    pub fn reset(&mut self) -> Result<(), String> {
        self.vars.clear();
        self.var_index.clear();
        self.initialized = false;
        self.values = self.graphs[0].consts.clone();
        Ok(())
    }

    /// Runs the model on one int8 input; returns the output dequantized. An error starts the
    /// stream over: a half-run model has neither its values nor consistent variables.
    pub fn invoke(&mut self, input: &[i8]) -> Result<Vec<f32>, String> {
        let result = self.infer(input);
        if result.is_err() {
            self.reset()?;
        }
        result
    }

    fn infer(&mut self, input: &[i8]) -> Result<Vec<f32>, String> {
        let g0 = self.graphs[0].clone();
        self.values[g0.inputs[0] as usize] = Data::I8(input.to_vec());
        let mut vals = std::mem::take(&mut self.values);
        self.run(0, &mut vals)?;
        let out = g0.outputs[0] as usize;
        let q = &g0.tensors[out].quant;
        let r = match &vals[out] {
            Data::I8(v) => v
                .iter()
                .map(|&x| (x as i32 - q.z()) as f32 * q.s())
                .collect(),
            Data::U8(v) => v
                .iter()
                .map(|&x| (x as i32 - q.z()) as f32 * q.s())
                .collect(),
            _ => return Err("unexpected output type".into()),
        };
        self.values = vals;
        Ok(r)
    }

    fn var_for(&mut self, name: &str) -> usize {
        if let Some(&i) = self.var_index.get(name) {
            return i;
        }
        self.vars.push(Vec::new());
        let i = self.vars.len() - 1;
        self.var_index.insert(name.to_string(), i);
        i
    }

    fn run(&mut self, gi: usize, v: &mut [Data]) -> Result<(), String> {
        let g = self.graphs[gi].clone();
        for op in &g.ops {
            let t = |i: i32| &g.tensors[i as usize];
            let i8s = |v: &[Data], i: i32| -> Result<Vec<i8>, String> {
                match &v[i as usize] {
                    Data::I8(x) => Ok(x.clone()),
                    other => Err(format!(
                        "{:?}: expected int8 tensor {i}, got {:?}",
                        op.kind,
                        std::mem::discriminant(other)
                    )),
                }
            };
            let i32s = |v: &[Data], i: i32| -> Result<Vec<i32>, String> {
                match &v[i as usize] {
                    Data::I32(x) => Ok(x.clone()),
                    _ => Err(format!("{:?}: expected int32 tensor {i}", op.kind)),
                }
            };
            let out = op.outputs.first().copied().unwrap_or(-1);
            match op.kind {
                OpKind::CallOnce => {
                    if !self.initialized {
                        self.initialized = true;
                        let sub = op.opts.subgraph as usize;
                        let mut sv = self
                            .graphs
                            .get(sub)
                            .ok_or("CALL_ONCE: no subgraph")?
                            .consts
                            .clone();
                        self.run(sub, &mut sv)?;
                    }
                }
                OpKind::VarHandle => {
                    let i = self.var_for(&op.var);
                    v[out as usize] = Data::Res(i);
                }
                OpKind::ReadVariable => {
                    let Data::Res(i) = v[op.inputs[0] as usize] else {
                        return Err("READ_VARIABLE: no handle".into());
                    };
                    let n: usize = t(out).shape.iter().product();
                    let mut d = self.vars[i].clone();
                    d.resize(n, t(out).quant.z() as i8);
                    v[out as usize] = Data::I8(d);
                }
                OpKind::AssignVariable => {
                    let Data::Res(i) = v[op.inputs[0] as usize] else {
                        return Err("ASSIGN_VARIABLE: no handle".into());
                    };
                    self.vars[i] = i8s(v, op.inputs[1])?;
                }
                OpKind::Reshape => v[out as usize] = Data::I8(i8s(v, op.inputs[0])?),
                OpKind::Concat => {
                    let ot = t(out);
                    let rank = ot.shape.len() as i32;
                    let axis = if op.opts.axis < 0 {
                        op.opts.axis + rank
                    } else {
                        op.opts.axis
                    } as usize;
                    let outer: usize = ot.shape[..axis].iter().product();
                    let inv = 1.0 / ot.quant.s();
                    let mut parts = Vec::new();
                    for &i in &op.inputs {
                        let it = t(i);
                        let inner: usize = it.shape[axis..].iter().product();
                        parts.push((i8s(v, i)?, inner, it.quant.clone()));
                    }
                    let mut o = Vec::with_capacity(ot.shape.iter().product());
                    for k in 0..outer {
                        for (d, inner, q) in &parts {
                            let chunk = &d[k * inner..(k + 1) * inner];
                            if q.s() == ot.quant.s() && q.z() == ot.quant.z() {
                                o.extend_from_slice(chunk);
                            } else {
                                let scale = q.s() * inv;
                                let bias = -(q.z() as f32) * scale;
                                o.extend(chunk.iter().map(|&x| {
                                    ((x as f32 * scale + bias).round() as i32 + ot.quant.z())
                                        .clamp(-128, 127) as i8
                                }));
                            }
                        }
                    }
                    v[out as usize] = Data::I8(o);
                }
                OpKind::StridedSlice => {
                    let it = t(op.inputs[0]);
                    let d = i8s(v, op.inputs[0])?;
                    let (b, e, s) = (
                        i32s(v, op.inputs[1])?,
                        i32s(v, op.inputs[2])?,
                        i32s(v, op.inputs[3])?,
                    );
                    let shape = &it.shape;
                    let st = strides(shape);
                    let mut ranges = Vec::new();
                    for ax in 0..shape.len() {
                        let n = shape[ax] as i32;
                        let stride = s[ax];
                        if stride <= 0 {
                            return Err("STRIDED_SLICE: only positive strides".into());
                        }
                        let norm = |x: i32| if x < 0 { x + n } else { x };
                        let mut lo = if op.opts.begin_mask & (1 << ax) != 0 {
                            0
                        } else {
                            norm(b[ax]).clamp(0, n)
                        };
                        let mut hi = if op.opts.end_mask & (1 << ax) != 0 {
                            n
                        } else {
                            norm(e[ax]).clamp(0, n)
                        };
                        if op.opts.shrink_mask & (1 << ax) != 0 {
                            lo = norm(b[ax]);
                            hi = lo + 1;
                        }
                        ranges.push(
                            (lo as usize..hi.max(lo) as usize)
                                .step_by(stride as usize)
                                .collect::<Vec<_>>(),
                        );
                    }
                    let mut o = Vec::new();
                    let mut idx = vec![0usize; shape.len()];
                    if ranges.iter().all(|r| !r.is_empty()) {
                        'outer: loop {
                            let off: usize = idx
                                .iter()
                                .enumerate()
                                .map(|(a, &k)| ranges[a][k] * st[a])
                                .sum();
                            o.push(d[off]);
                            for a in (0..shape.len()).rev() {
                                idx[a] += 1;
                                if idx[a] < ranges[a].len() {
                                    continue 'outer;
                                }
                                idx[a] = 0;
                            }
                            break;
                        }
                    }
                    v[out as usize] = Data::I8(o);
                }
                OpKind::SplitV => {
                    let it = t(op.inputs[0]);
                    let d = i8s(v, op.inputs[0])?;
                    let sizes = i32s(v, op.inputs[1])?;
                    let rank = it.shape.len() as i32;
                    let axis = i32s(v, op.inputs[2])?[0];
                    let axis = if axis < 0 { axis + rank } else { axis } as usize;
                    let total = it.shape[axis] as i32;
                    let known: i32 = sizes.iter().filter(|&&x| x >= 0).sum();
                    let sizes: Vec<usize> = sizes
                        .iter()
                        .map(|&x| {
                            if x < 0 {
                                (total - known) as usize
                            } else {
                                x as usize
                            }
                        })
                        .collect();
                    let outer: usize = it.shape[..axis].iter().product();
                    let inner: usize = it.shape[axis + 1..].iter().product();
                    let mut start = 0;
                    for (k, &o_t) in op.outputs.iter().enumerate() {
                        let n = sizes[k];
                        let mut o = Vec::with_capacity(outer * n * inner);
                        for b in 0..outer {
                            let base = b * it.shape[axis] * inner + start * inner;
                            o.extend_from_slice(&d[base..base + n * inner]);
                        }
                        start += n;
                        v[o_t as usize] = Data::I8(o);
                    }
                }
                OpKind::Conv | OpKind::Depthwise => {
                    let (it, ft, ot) = (t(op.inputs[0]), t(op.inputs[1]), t(out));
                    let (x, w) = (i8s(v, op.inputs[0])?, i8s(v, op.inputs[1])?);
                    let bias = match op.inputs.get(2) {
                        Some(&b) if b >= 0 => i32s(v, b)?,
                        _ => vec![],
                    };
                    let (ih, iw, ic) = (it.shape[1], it.shape[2], it.shape[3]);
                    let (kh, kw) = (ft.shape[1], ft.shape[2]);
                    let (oh, ow, oc) = (ot.shape[1], ot.shape[2], ot.shape[3]);
                    let o = &op.opts;
                    let (pad_h, pad_w) = if o.padding_valid {
                        (0, 0)
                    } else {
                        let ph = (((oh - 1) * o.stride_h as usize
                            + (kh - 1) * o.dilation_h as usize
                            + 1) as i64
                            - ih as i64)
                            .max(0)
                            / 2;
                        let pw = (((ow - 1) * o.stride_w as usize
                            + (kw - 1) * o.dilation_w as usize
                            + 1) as i64
                            - iw as i64)
                            .max(0)
                            / 2;
                        (ph, pw)
                    };
                    let in_off = -it.quant.z();
                    let out_z = ot.quant.z();
                    let (amin, amax) = act_range(o.activation, &ot.quant, -128, 127);
                    let mults: Vec<(i32, i32)> = (0..oc)
                        .map(|c| {
                            let ws = ft
                                .quant
                                .scale
                                .get(c)
                                .or(ft.quant.scale.first())
                                .copied()
                                .unwrap_or(1.0);
                            quantize_multiplier(
                                it.quant.s() as f64 * ws as f64 / ot.quant.s() as f64,
                            )
                        })
                        .collect();
                    let mut res = vec![0i8; oh * ow * oc];
                    for y in 0..oh {
                        for xo in 0..ow {
                            for c in 0..oc {
                                let mut acc: i32 = 0;
                                for ky in 0..kh {
                                    let iy = (y * o.stride_h as usize + ky * o.dilation_h as usize)
                                        as i64
                                        - pad_h;
                                    if iy < 0 || iy >= ih as i64 {
                                        continue;
                                    }
                                    for kx in 0..kw {
                                        let ix = (xo * o.stride_w as usize
                                            + kx * o.dilation_w as usize)
                                            as i64
                                            - pad_w;
                                        if ix < 0 || ix >= iw as i64 {
                                            continue;
                                        }
                                        let xb = (iy as usize * iw + ix as usize) * ic;
                                        if op.kind == OpKind::Conv {
                                            let wb = ((c * kh + ky) * kw + kx) * ic;
                                            for k in 0..ic {
                                                acc +=
                                                    (x[xb + k] as i32 + in_off) * w[wb + k] as i32;
                                            }
                                        } else {
                                            let mult = o.depth_multiplier as usize;
                                            let ich = c / mult;
                                            acc += (x[xb + ich] as i32 + in_off)
                                                * w[(ky * kw + kx) * oc + c] as i32;
                                        }
                                    }
                                }
                                if let Some(b) = bias.get(c) {
                                    acc += b;
                                }
                                let (m, s) = mults[c];
                                res[(y * ow + xo) * oc + c] =
                                    (mbqm(acc, m, s) + out_z).clamp(amin, amax) as i8;
                            }
                        }
                    }
                    v[out as usize] = Data::I8(res);
                }
                OpKind::FullyConnected => {
                    let (it, ft, ot) = (t(op.inputs[0]), t(op.inputs[1]), t(out));
                    let (x, w) = (i8s(v, op.inputs[0])?, i8s(v, op.inputs[1])?);
                    let bias = match op.inputs.get(2) {
                        Some(&b) if b >= 0 => i32s(v, b)?,
                        _ => vec![],
                    };
                    let (outs, depth) = (ft.shape[0], ft.shape[1]);
                    let batches = x.len() / depth;
                    let (amin, amax) = act_range(op.opts.activation, &ot.quant, -128, 127);
                    let mut res = Vec::with_capacity(batches * outs);
                    for bt in 0..batches {
                        for o in 0..outs {
                            let mut acc: i32 = (0..depth)
                                .map(|k| {
                                    (x[bt * depth + k] as i32 - it.quant.z())
                                        * w[o * depth + k] as i32
                                })
                                .sum();
                            if let Some(b) = bias.get(o) {
                                acc += b;
                            }
                            let ws = ft
                                .quant
                                .scale
                                .get(o)
                                .or(ft.quant.scale.first())
                                .copied()
                                .unwrap_or(1.0);
                            let (m, s) = quantize_multiplier(
                                it.quant.s() as f64 * ws as f64 / ot.quant.s() as f64,
                            );
                            res.push((mbqm(acc, m, s) + ot.quant.z()).clamp(amin, amax) as i8);
                        }
                    }
                    v[out as usize] = Data::I8(res);
                }
                OpKind::Logistic => {
                    let (it, ot) = (t(op.inputs[0]), t(out));
                    let x = i8s(v, op.inputs[0])?;
                    let o = x
                        .iter()
                        .map(|&q| {
                            let f = (q as i32 - it.quant.z()) as f32 * it.quant.s();
                            let s = 1.0 / (1.0 + (-f).exp());
                            ((s / ot.quant.s()).round() as i32 + ot.quant.z()).clamp(-128, 127)
                                as i8
                        })
                        .collect();
                    v[out as usize] = Data::I8(o);
                }
                OpKind::Quantize => {
                    let (it, ot) = (t(op.inputs[0]), t(out));
                    let x = i8s(v, op.inputs[0])?;
                    let (m, s) = quantize_multiplier(it.quant.s() as f64 / ot.quant.s() as f64);
                    let req = |q: i8| mbqm(q as i32 - it.quant.z(), m, s) + ot.quant.z();
                    v[out as usize] = match ot.ty {
                        T_UINT8 => {
                            Data::U8(x.iter().map(|&q| req(q).clamp(0, 255) as u8).collect())
                        }
                        T_INT8 => {
                            Data::I8(x.iter().map(|&q| req(q).clamp(-128, 127) as i8).collect())
                        }
                        _ => return Err("QUANTIZE: unsupported output type".into()),
                    };
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requantization_matches_tflite() {
        // QuantizeMultiplier(0.5) = (2^30, 0); MultiplyByQuantizedMultiplier rounds half away.
        assert_eq!(quantize_multiplier(0.5), (1 << 30, 0));
        assert_eq!(quantize_multiplier(1.0), (1 << 30, 1));
        let (m, s) = quantize_multiplier(0.25);
        assert_eq!(mbqm(10, m, s), 3); // 2.5 → 3
        assert_eq!(mbqm(-10, m, s), -3); // -2.5 → -3 (away from zero)
        assert_eq!(mbqm(9, m, s), 3); // 2.25: double rounding (4.5 → 5, then 2.5 → 3), as TFLite
        assert_eq!(rounding_div_pot(-5, 1), -3);
    }

    #[test]
    fn a_failed_run_leaves_a_working_model() {
        let tensor = TensorInfo {
            shape: vec![1],
            ty: T_INT8,
            quant: Quant::default(),
        };
        // The output is the input; the subgraph of the variables is missing.
        let mut model = Interpreter {
            graphs: vec![Graph {
                tensors: vec![tensor],
                consts: vec![Data::None],
                inputs: vec![0],
                outputs: vec![0],
                ops: vec![Op {
                    kind: OpKind::CallOnce,
                    inputs: vec![],
                    outputs: vec![],
                    opts: Opts {
                        subgraph: 1,
                        ..Opts::default()
                    },
                    var: String::new(),
                }],
            }],
            values: vec![Data::None],
            vars: vec![],
            var_index: HashMap::new(),
            initialized: false,
        };
        assert!(model.invoke(&[7]).is_err());
        assert!(model.invoke(&[7]).is_err()); // not a panic, and not taken for initialized
        model.graphs[0].ops.clear();
        assert_eq!(model.invoke(&[7]).unwrap(), vec![7.0]);
    }
}
