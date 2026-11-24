use std::collections::HashMap;

use crate::{
    catalog::DataType,
    exec::exec::{Bitmap, Datum, Expr, Scalar, Vector, VectorData},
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
        r
    }
    fn register(&mut self, name: &'static str, args: Vec<DataType>, ret: DataType, kernel: Kernel) {
        let s = Signature { args, kernel, ret };
        self.functions.entry(name).or_default().push(s);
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
pub fn binary_f64(left: Datum, right: Datum, op: fn(f64, f64) -> f64) -> Result<Datum, String> {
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
                len: len,
            },
            Datum::Constant {
                value: Scalar::F64(r_val),
                len: _,
            },
        ) => Ok(Datum::Constant {
            value: Scalar::F64(op(l_val, r_val)),
            len,
        }),
        (a, b) => Err(format!(
            "arithmetic needs (Float64, Float64), got ({:?}, {:?})",
            a.data_type(),
            b.data_type()
        )),
    }
}
