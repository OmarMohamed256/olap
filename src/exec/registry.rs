use std::collections::HashMap;

use crate::{
    catalog::DataType,
    exec::exec::{Bitmap, Datum, Expr, Scalar, Vector, VectorData, civil_from_days},
};

pub type Kernel = fn(args: Vec<Datum>) -> Result<Datum, String>;
pub fn add(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary_f64(left, right, |a, b| a + b)
}
pub fn subtract(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary_f64(left, right, |a, b| a - b)
}
pub fn multiply(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary_f64(left, right, |a, b| a * b)
}
pub fn divide(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary_f64(left, right, |a, b| a / b)
}

pub struct Signature {
    pub args: Vec<DataType>,
    pub ret: DataType,
    pub kernel: Kernel,
}
pub struct Registry {
    functions: HashMap<&'static str, Vec<Signature>>, // name -> its overloads
}
impl Registry {
    pub fn new() -> Self {
        let mut r = Registry {
            functions: HashMap::new(),
        };
        r.register(
            "add",
            vec![DataType::Float64, DataType::Float64],
            DataType::Float64,
            add,
        );
        r.register(
            "subtract",
            vec![DataType::Float64, DataType::Float64],
            DataType::Float64,
            subtract,
        );
        r.register(
            "multiply",
            vec![DataType::Float64, DataType::Float64],
            DataType::Float64,
            multiply,
        );
        r.register(
            "divide",
            vec![DataType::Float64, DataType::Float64],
            DataType::Float64,
            divide,
        );
        r.register_comparisons::<i64>(DataType::Int64);
        r.register_comparisons::<f64>(DataType::Float64);
        r.register_comparisons::<i32>(DataType::Date);
        r.register(
            "subtract",
            vec![DataType::Date, DataType::Int64],
            DataType::Date,
            subtract_days,
        );
        r.register(
            "like",
            vec![DataType::Varchar, DataType::Varchar],
            DataType::Boolean,
            like,
        );
        r.register(
            "extract_year",
            vec![DataType::Date],
            DataType::Int64,
            extract_year,
        );
        r
    }
    fn register(&mut self, name: &'static str, args: Vec<DataType>, ret: DataType, kernel: Kernel) {
        let s = Signature { args, kernel, ret };
        self.functions.entry(name).or_default().push(s);
    }
    // eq, ne, lt, le, gt, ge for one type. T and ty must name the same type.
    fn register_comparisons<T: Native>(&mut self, ty: DataType) {
        self.register("eq", vec![ty, ty], DataType::Boolean, eq::<T>);
        self.register("ne", vec![ty, ty], DataType::Boolean, ne::<T>);
        self.register("lt", vec![ty, ty], DataType::Boolean, lt::<T>);
        self.register("le", vec![ty, ty], DataType::Boolean, le::<T>);
        self.register("gt", vec![ty, ty], DataType::Boolean, gt::<T>);
        self.register("ge", vec![ty, ty], DataType::Boolean, ge::<T>);
    }
    pub fn call(&self, name: &str, args: Vec<Expr>, input: &[DataType]) -> Result<Expr, String> {
        let mut types = Vec::with_capacity(args.len());
        for a in &args {
            // borrow: args itself moves into the Call node below
            types.push(a.data_type(input));
        }
        let overloads = self
            .functions
            .get(name)
            .ok_or_else(|| format!("unknown function {name}"))?;
        let sig = overloads
            .iter()
            .find(|s| s.args == types)
            .ok_or_else(|| format!("no function {name} for argument types {types:?}"))?;
        Ok(Expr::Call {
            kernel: sig.kernel,
            ret: sig.ret,
            args,
        })
    }
}
pub fn binary_f64(
    left: Datum,
    right: Datum,
    op: impl Fn(f64, f64) -> f64,
) -> Result<Datum, String> {
    match (left, right) {
        (
            Datum::Flat(Vector {
                data: VectorData::Float64(mut l),
                validity: lv,
            }),
            Datum::Flat(Vector {
                data: VectorData::Float64(r),
                validity: rv,
            }),
        ) => {
            for (x, &y) in l.iter_mut().zip(&r) {
                *x = op(*x, y); // result overwrites the left input, in place
            }
            Ok(Datum::Flat(Vector {
                data: VectorData::Float64(l),
                validity: Bitmap::and(&lv, &rv),
            }))
        }
        (
            Datum::Flat(Vector {
                data: VectorData::Float64(mut l),
                validity: lv,
            }),
            Datum::Constant {
                value: Scalar::F64(r_val),
                len: _,
            },
        ) => {
            for x in &mut l {
                *x = op(*x, r_val);
            }
            Ok(Datum::Flat(Vector {
                data: VectorData::Float64(l),
                validity: lv,
            }))
        }
        (
            Datum::Constant {
                value: Scalar::F64(l_val),
                len: _,
            },
            Datum::Flat(Vector {
                data: VectorData::Float64(mut r),
                validity: rv,
            }),
        ) => {
            for x in &mut r {
                *x = op(l_val, *x);
            }
            Ok(Datum::Flat(Vector {
                data: VectorData::Float64(r),
                validity: rv,
            }))
        }
        (
            Datum::Constant {
                value: Scalar::F64(l_val),
                len,
            },
            Datum::Constant {
                value: Scalar::F64(r_val),
                len: _,
            },
        ) => Ok(Datum::Constant {
            value: Scalar::F64(op(l_val, r_val)),
            len,
        }),
        (Datum::Dictionary(_), _) | (_, Datum::Dictionary(_)) => Err(
            "binary: kernels never see dictionaries; eval peels or flattens them first".to_string(),
        ),
        (a, b) => Err(format!(
            "arithmetic needs (Float64, Float64), got ({:?}, {:?})",
            a.data_type(),
            b.data_type()
        )),
    }
}

// A fixed-width type a column can hold: i64 (Int64), f64 (Float64), i32 (Date), bool (Boolean).
pub trait Native: Copy + PartialOrd {
    fn values(data: &VectorData) -> Option<&[Self]>; // the column's values, if it holds this type
    fn scalar(value: &Scalar) -> Option<Self>; // one value, if it is this type
    fn into_data(values: Vec<Self>) -> VectorData;
    fn into_scalar(value: Self) -> Scalar;
}
impl Native for i64 {
    fn values(data: &VectorData) -> Option<&[i64]> {
        match data {
            VectorData::Int64(v) => Some(v),
            _ => None,
        }
    }

    fn scalar(value: &Scalar) -> Option<i64> {
        value.as_i64()
    }

    fn into_data(values: Vec<Self>) -> VectorData {
        VectorData::Int64(values)
    }

    fn into_scalar(value: Self) -> Scalar {
        Scalar::I64(value)
    }
}
impl Native for i32 {
    fn values(data: &VectorData) -> Option<&[i32]> {
        match data {
            VectorData::Date(v) => Some(v),
            _ => None,
        }
    }

    fn scalar(value: &Scalar) -> Option<i32> {
        value.as_date()
    }
    fn into_data(values: Vec<Self>) -> VectorData {
        VectorData::Date(values)
    }

    fn into_scalar(value: Self) -> Scalar {
        Scalar::Date(value)
    }
}
impl Native for f64 {
    fn values(data: &VectorData) -> Option<&[f64]> {
        match data {
            VectorData::Float64(v) => Some(v),
            _ => None,
        }
    }

    fn scalar(value: &Scalar) -> Option<f64> {
        value.as_f64()
    }
    fn into_data(values: Vec<Self>) -> VectorData {
        VectorData::Float64(values)
    }

    fn into_scalar(value: Self) -> Scalar {
        Scalar::F64(value)
    }
}
impl Native for bool {
    fn values(data: &VectorData) -> Option<&[bool]> {
        match data {
            VectorData::Boolean(v) => Some(v),
            _ => None,
        }
    }

    fn scalar(value: &Scalar) -> Option<bool> {
        match value {
            Scalar::Bool(v) => Some(*v),
            _ => None,
        }
    }
    fn into_data(values: Vec<Self>) -> VectorData {
        VectorData::Boolean(values)
    }

    fn into_scalar(value: Self) -> Scalar {
        Scalar::Bool(value)
    }
}
fn binary<L: Native, R: Native, O: Native>(
    left: Datum,
    right: Datum,
    op: impl Fn(L, R) -> O,
) -> Result<Datum, String> {
    match (left, right) {
        (Datum::Flat(l), Datum::Flat(r)) => {
            let l_val = L::values(&l.data)
                .ok_or_else(|| "binary: left column has the wrong type".to_string())?;
            let r_val = R::values(&r.data)
                .ok_or_else(|| "binary: right column has the wrong type".to_string())?;
            let out: Vec<O> = l_val.iter().zip(r_val).map(|(&a, &b)| op(a, b)).collect();

            Ok(Datum::Flat(Vector {
                data: O::into_data(out),
                validity: Bitmap::and(&l.validity, &r.validity),
            }))
        }
        (Datum::Flat(l), Datum::Constant { value: r, .. }) => {
            let l_val = L::values(&l.data)
                .ok_or_else(|| "binary: left column has the wrong type".to_string())?;
            let r_val = R::scalar(&r)
                .ok_or_else(|| "binary: right value has the wrong type".to_string())?;
            // out is built before l.validity moves below, so the borrow of l.data has ended
            let out: Vec<O> = l_val.iter().map(|&a| op(a, r_val)).collect();
            Ok(Datum::Flat(Vector {
                data: O::into_data(out),
                validity: l.validity,
            }))
        }
        (Datum::Constant { value: l, .. }, Datum::Flat(r)) => {
            let l_val =
                L::scalar(&l).ok_or_else(|| "binary: left value has the wrong type".to_string())?;
            let r_val = R::values(&r.data)
                .ok_or_else(|| "binary: right column has the wrong type".to_string())?;
            let out: Vec<O> = r_val.iter().map(|&b| op(l_val, b)).collect();
            Ok(Datum::Flat(Vector {
                data: O::into_data(out),
                validity: r.validity,
            }))
        }
        (Datum::Constant { value: l, len }, Datum::Constant { value: r, .. }) => {
            let l_val =
                L::scalar(&l).ok_or_else(|| "binary: left value has the wrong type".to_string())?;
            let r_val = R::scalar(&r)
                .ok_or_else(|| "binary: right value has the wrong type".to_string())?;

            let out: O = op(l_val, r_val);
            Ok(Datum::Constant {
                value: O::into_scalar(out),
                len,
            })
        }
        (Datum::Dictionary(_), _) | (_, Datum::Dictionary(_)) => Err(
            "binary: kernels never see dictionaries; eval peels or flattens them first".to_string(),
        ),
    }
}

// The one-argument twin of binary: runs op on every value of a column, or once on a constant.
fn unary<I: Native, O: Native>(input: Datum, op: impl Fn(I) -> O) -> Result<Datum, String> {
    match input {
        Datum::Flat(v) => {
            let i_val =
                I::values(&v.data).ok_or_else(|| "unary: column has the wrong type".to_string())?;
            let out = i_val.iter().map(|&x| op(x)).collect();
            Ok(Datum::Flat(Vector {
                data: O::into_data(out),
                validity: v.validity,
            }))
        }
        Datum::Constant { value, len } => {
            let x = I::scalar(&value)
                .ok_or_else(|| "unary: constant has the wrong type".to_string())?;
            Ok(Datum::Constant {
                value: O::into_scalar(op(x)),
                len,
            })
        }
        Datum::Dictionary(_) => {
            Err("unary: kernels never see dictionaries; eval peels or flattens them first".to_string())
        }
    }
}
// Comparisons on f64 use IEEE rules: any comparison with NaN is false, except ne.
pub fn lt<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a < b)
}

pub fn eq<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a == b)
}

pub fn ne<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a != b)
}

pub fn le<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a <= b)
}

pub fn gt<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a > b)
}

pub fn ge<T: Native>(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<T, T, bool>(left, right, |a, b| a >= b)
}

// date - integer: subtracts days, as PostgreSQL's date - integer does.
// n as i32 wraps if n doesn't fit in an i32 (about ±5.8 million years of days).
pub fn subtract_days(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let left = it.next().unwrap();
    let right = it.next().unwrap();
    binary::<i32, i64, i32>(left, right, |d, n| d - n as i32)
}
// A LIKE pattern, classified once per call so each row runs one plain string test.
enum Like {
    Exact(String),
    StartsWith(String),
    EndsWith(String),
    Contains(String),
    General(Vec<char>),
}
impl Like {
    fn matches(&self, s: &str) -> bool {
        match self {
            Like::Exact(v) => s == v,
            Like::StartsWith(v) => s.starts_with(v.as_str()),
            Like::Contains(v) => s.contains(v.as_str()),
            Like::EndsWith(v) => s.ends_with(v.as_str()),
            Like::General(p) => like_general(p, s),
        }
    }
}
fn like_general(p: &[char], s: &str) -> bool {
    let mut si = 0; // where we are in the text
    let mut pi = 0; // where we are in the pattern
    let mut star: Option<(usize, usize)> = None; // the last %: (pattern spot after it, text spot it started at)
    while si < s.len() {
        let c = s[si..].chars().next().unwrap();
        if pi < p.len() && p[pi] == '%' {
            star = Some((pi + 1, si));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '_' || p[pi] == c) {
            pi += 1;
            si += c.len_utf8();
        } else if let Some((sp, ss)) = star {
            let skipped = s[ss..].chars().next().unwrap();
            let ss = ss + skipped.len_utf8();
            star = Some((sp, ss));
            pi = sp;
            si = ss;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&ch| ch == '%')
}
fn classify(pattern: &str) -> Like {
    if pattern.contains('_') {
        return Like::General(pattern.chars().collect());
    }
    let parts: Vec<&str> = pattern.split('%').collect();
    match parts.as_slice() {
        [exact] => Like::Exact(exact.to_string()),
        [prefix, ""] => Like::StartsWith(prefix.to_string()),
        ["", suffix] => Like::EndsWith(suffix.to_string()),
        ["", middle, ""] => Like::Contains(middle.to_string()),
        _ => Like::General(pattern.chars().collect()),
    }
}
// text LIKE pattern: the arguments come in SQL order, (text, pattern).
pub fn like(args: Vec<Datum>) -> Result<Datum, String> {
    let mut it = args.into_iter();
    let text = it.next().unwrap();
    let pattern = it.next().unwrap();
    let Datum::Constant {
        value: Scalar::String(p),
        ..
    } = pattern
    else {
        return Err("like: the pattern must be a constant string".to_string());
    };

    let Datum::Flat(Vector {
        data: VectorData::Varchar(s),
        validity,
    }) = text
    else {
        return Err("like: the text must be a flat Varchar column".to_string());
    };

    let m = classify(&p);
    let mut out = Vec::with_capacity(s.len());
    for i in 0..s.len() {
        out.push(m.matches(s.get(i)));
    }
    Ok(Datum::Flat(Vector {
        data: VectorData::Boolean(out),
        validity,
    }))
}

// extract(year from date): the calendar year of a date.
pub fn extract_year(args: Vec<Datum>) -> Result<Datum, String> {
    let date = args.into_iter().next().unwrap();
    unary::<i32, i64>(date, |days| civil_from_days(days).0 as i64)
}
