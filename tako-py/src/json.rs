//! JSON through `orjson`.

use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;

static DUMPS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static LOADS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

pub fn dumps<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
  let py = value.py();
  DUMPS.import(py, "orjson", "dumps")?.call1((value,))
}

pub fn loads<'py>(text: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
  let py = text.py();
  LOADS.import(py, "orjson", "loads")?.call1((text,))
}
