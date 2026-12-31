//! Float matrices: `mmu` (and `$` on float operands), `inv`, `lsq`. A
//! matrix is a list of float vectors, its rows.
use super::{length, type_err};
use crate::{Column, error::QError, value::Value};

enum Shape<'a> {
    Vector(&'a [f64]),
    Matrix(Vec<&'a [f64]>),
}

fn float_row(value: &Value) -> Option<&[f64]> {
    match value {
        Value::Vector(Column::Floats(v)) => Some(v),
        _ => None,
    }
}

fn shape(value: &Value) -> Result<Shape<'_>, QError> {
    match value {
        Value::Vector(Column::Floats(v)) => Ok(Shape::Vector(v)),
        Value::List(rows) if !rows.is_empty() => {
            let rows = rows.iter().map(float_row).collect::<Option<Vec<_>>>().ok_or_else(type_err)?;
            if rows.iter().any(|r| r.len() != rows[0].len()) {
                return Err(length());
            }
            Ok(Shape::Matrix(rows))
        }
        _ => Err(type_err()),
    }
}

fn floats(v: Vec<f64>) -> Value {
    Value::Vector(Column::Floats(v.into()))
}

fn matrix(rows: Vec<Vec<f64>>) -> Value {
    Value::List(rows.into_iter().map(floats).collect())
}

fn dot(a: &[f64], b: impl Iterator<Item = f64>) -> f64 {
    a.iter().zip(b).fold(0.0, |s, (x, y)| s + x * y)
}

/// Whether a value is a float vector or a matrix of float rows, the
/// operands for which `$` multiplies.
pub(crate) fn is_float_operand(value: &Value) -> bool {
    matches!(value, Value::Vector(Column::Floats(_)))
        || matches!(value, Value::List(rows) if !rows.is_empty() && rows.iter().all(|r| matches!(r, Value::Vector(Column::Floats(_)))))
}

/// `x mmu y`.
pub(crate) fn mmu(x: &Value, y: &Value) -> Result<Value, QError> {
    Ok(match (shape(x)?, shape(y)?) {
        (Shape::Vector(a), Shape::Vector(b)) => {
            if a.len() != b.len() { return Err(length()); }
            Value::Float(dot(a, b.iter().copied()))
        }
        (Shape::Matrix(a), Shape::Vector(b)) => {
            if a[0].len() != b.len() { return Err(length()); }
            floats(a.iter().map(|row| dot(row, b.iter().copied())).collect())
        }
        (Shape::Vector(a), Shape::Matrix(b)) => {
            if a.len() != b.len() { return Err(length()); }
            let m = b[0].len();
            floats((0..m).map(|j| dot(a, b.iter().map(|r| r[j]))).collect())
        }
        (Shape::Matrix(a), Shape::Matrix(b)) => {
            if a[0].len() != b.len() { return Err(length()); }
            matrix(multiply(&a, &b))
        }
    })
}

fn multiply(a: &[&[f64]], b: &[&[f64]]) -> Vec<Vec<f64>> {
    let m = b.first().map_or(0, |row| row.len());
    a.iter().map(|row| {
        if m < 8 {
            return (0..m).map(|j| dot(row, b.iter().map(|r| r[j]))).collect();
        }
        let mut output = vec![0.0; m];
        /*
         * Tiles only span independent columns. Each dot sees the same
         * inputs in the same order, with separate multiply and addition.
         */
        for (tile, accum) in output.chunks_mut(128).enumerate() {
            let start = tile * 128;
            for (&factor, rhs) in row.iter().zip(b) {
                let input = &rhs[start..start + accum.len()];
                for (sum, &v) in accum.iter_mut().zip(input) { *sum += factor * v; }
            }
        }
        output
    }).collect()
}

#[test]
fn product_column_tiles_keep_dot_order_and_tails() {
    for width in [1, 7, 8, 11, 127, 128, 129, 263] {
        let row = [1e30, 2.0, -1e30, -0.0, 3.0];
        let data: Vec<Vec<f64>> = (0..5).map(|i| (0..width).map(|j| ((j + i) % 17) as f64).collect()).collect();
        let b: Vec<&[f64]> = data.iter().map(Vec::as_slice).collect();
        let result = multiply(&[&row], &b);
        for j in 0..width {
            assert_eq!(result[0][j].to_bits(), dot(&row, b.iter().map(|r| r[j])).to_bits());
        }
    }
}

fn transpose(a: &[Vec<f64>]) -> Vec<Vec<f64>> {
    let m = a.first().map_or(0, Vec::len);
    (0..m).map(|j| a.iter().map(|r| r[j]).collect()).collect()
}

/// LU decomposition with partial pivoting, in place. `None` when singular.
fn lu(mut a: Vec<Vec<f64>>) -> Option<(Vec<Vec<f64>>, Vec<usize>)> {
    let n = a.len();
    let mut perm: Vec<usize> = (0..n).collect();
    for k in 0..n {
        let p = (k..n).max_by(|&i, &j| a[i][k].abs().partial_cmp(&a[j][k].abs()).unwrap_or(std::cmp::Ordering::Equal))?;
        a.swap(k, p);
        perm.swap(k, p);
        if a[k][k] == 0.0 || a[k][k].is_nan() {
            return None;
        }
        for i in k + 1..n {
            a[i][k] /= a[k][k];
            for j in k + 1..n {
                a[i][j] -= a[i][k] * a[k][j];
            }
        }
    }
    Some((a, perm))
}

fn lu_solve(a: &[Vec<f64>], perm: &[usize], b: &[f64]) -> Vec<f64> {
    let n = a.len();
    let mut y: Vec<f64> = (0..n).map(|i| b[perm[i]]).collect();
    for i in 0..n {
        for j in 0..i {
            y[i] -= a[i][j] * y[j];
        }
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut s = y[i];
        for j in i + 1..n {
            s -= a[i][j] * x[j];
        }
        x[i] = s / a[i][i];
    }
    x
}

fn inverse(a: Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    let n = a.len();
    match lu(a) {
        None => vec![vec![f64::NAN; n]; n],
        Some((lu, perm)) => {
            let columns: Vec<Vec<f64>> = (0..n).map(|c| {
                let e: Vec<f64> = (0..n).map(|i| if i == c { 1.0 } else { 0.0 }).collect();
                lu_solve(&lu, &perm, &e)
            }).collect();
            transpose(&columns)
        }
    }
}

/// `inv x`: the inverse of a square float matrix; nulls when singular.
pub(crate) fn inv(x: &Value) -> Result<Value, QError> {
    let Shape::Matrix(a) = shape(x)? else { return Err(type_err()) };
    if a.len() != a[0].len() {
        return Err(length());
    }
    Ok(matrix(inverse(a.into_iter().map(<[f64]>::to_vec).collect())))
}

/// `x lsq y`: the least-squares solution `b` of `b mmu y = x`.
pub(crate) fn lsq(x: &Value, y: &Value) -> Result<Value, QError> {
    let (Shape::Matrix(a), Shape::Matrix(b)) = (shape(x)?, shape(y)?) else { return Err(length()) };
    if a[0].len() != b[0].len() {
        return Err(length());
    }
    if b[0].is_empty() { return Err(length()); }
    /*
     * Factor the symmetric Gram matrix once. The rounded results of fused
     * updates are visible through q serialization, even for an exact fit.
     */
    let predictors = b.len();
    let mut upper = vec![vec![0.0; predictors]; predictors];
    for (i, row) in upper.iter_mut().enumerate() {
        for j in i..predictors {
            row[j] = dot(b[i], b[j].iter().copied());
        }
    }
    for i in 0..predictors {
        let (top, below) = upper.split_at_mut(i + 1);
        let pivot = &mut top[i];
        let diagonal = pivot[i].sqrt();
        pivot[i] = diagonal;
        for elem in &mut pivot[i + 1..] { *elem /= diagonal; }
        for (offset, row) in below.iter_mut().enumerate() {
            let j = i + 1 + offset;
            for k in j..predictors {
                row[k] = (-pivot[j]).mul_add(pivot[k], row[k]);
            }
        }
    }
    let mut result = Vec::with_capacity(a.len());
    for response in a {
        let mut coefficients: Vec<_> = b.iter().map(|row| dot(response, row.iter().copied())).collect();
        for (i, row) in upper.iter().enumerate() {
            coefficients[i] /= row[i];
            let solved = coefficients[i];
            for j in i + 1..predictors {
                coefficients[j] = (-solved).mul_add(row[j], coefficients[j]);
            }
        }
        for i in (0..predictors).rev() {
            let mut residual = coefficients[i];
            for (coefficient, factor) in coefficients[i+1..].iter().zip(&upper[i][i+1..]) {
                residual = (-coefficient).mul_add(*factor, residual);
            }
            coefficients[i] = residual / upper[i][i];
        }
        for coefficient in &mut coefficients {
            if coefficient.is_nan() { *coefficient = f64::from_bits(0xfff8_0000_0000_0000); }
        }
        result.push(coefficients);
    }
    Ok(matrix(result))
}
