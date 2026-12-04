use pyo3::conversion::IntoPyObjectExt;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use qmt_quote::formula::{FormulaSession, PublicRead, ReadKind};
use serde_json::Value;
use std::{io, path::PathBuf, sync::Mutex, time::Duration};

/// Read public data from the Big QMT client cache.
#[pyclass(frozen, module = "qmtcli_rs")]
struct BigQmt {
    root: PathBuf,
    timeout: Duration,
    session: Mutex<Option<FormulaSession>>,
}

#[pymethods]
impl BigQmt {
    #[new]
    #[pyo3(signature = (path, *, timeout = 5.0))]
    fn new(path: PathBuf, timeout: f64) -> PyResult<Self> {
        if path.as_os_str().is_empty() {
            return Err(PyValueError::new_err(
                "requires an explicit QMT installation root",
            ));
        }
        if !(0.1..=60.0).contains(&timeout) {
            return Err(PyValueError::new_err("timeout must be 0.1 to 60 seconds"));
        }
        Ok(Self {
            root: std::path::absolute(path)?,
            timeout: Duration::from_secs_f64(timeout),
            session: Mutex::new(None),
        })
    }

    fn instrument_detail<'py>(
        &self,
        py: Python<'py>,
        symbol: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.read(py, ReadKind::Instrument, vec![symbol], 1)
    }

    #[pyo3(signature = (symbols, *, count = 2))]
    fn daily_bars<'py>(
        &self,
        py: Python<'py>,
        symbols: Vec<String>,
        count: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.read(py, ReadKind::Daily, symbols, count)
    }

    fn full_tick<'py>(&self, py: Python<'py>, symbols: Vec<String>) -> PyResult<Bound<'py, PyAny>> {
        self.read(py, ReadKind::Snapshot, symbols, 1)
    }
}

impl BigQmt {
    fn read<'py>(
        &self,
        py: Python<'py>,
        kind: ReadKind,
        symbols: Vec<String>,
        count: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let query = PublicRead::new(kind, symbols, count)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        let value = py.detach(|| -> qmt_quote::Result<Value> {
            let mut slot = self
                .session
                .lock()
                .map_err(|_| "formula session lock poisoned")?;
            let mut session = match slot.take() {
                Some(session) => session,
                None => FormulaSession::connect(&self.root, self.timeout)?,
            };
            let value = session.read(&query)?;
            *slot = Some(session);
            Ok(value)
        });
        let value = value.map_err(|error| match error.downcast::<io::Error>() {
            Ok(error) => PyErr::from(*error),
            Err(error) => PyRuntimeError::new_err(error.to_string()),
        })?;
        to_python(py, value)
    }
}

fn to_python(py: Python<'_>, value: Value) -> PyResult<Bound<'_, PyAny>> {
    match value {
        Value::Null => Ok(py.None().into_bound(py)),
        Value::Bool(value) => value.into_bound_py_any(py),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                value.into_bound_py_any(py)
            } else if let Some(value) = value.as_u64() {
                value.into_bound_py_any(py)
            } else {
                value.as_f64().into_bound_py_any(py)
            }
        }
        Value::String(value) => value.into_bound_py_any(py),
        Value::Array(values) => {
            let list = PyList::empty(py);
            for value in values {
                list.append(to_python(py, value)?)?;
            }
            Ok(list.into_any())
        }
        Value::Object(values) => {
            let dict = PyDict::new(py);
            for (key, value) in values {
                dict.set_item(key, to_python(py, value)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

#[pymodule]
fn qmtcli_rs(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<BigQmt>()
}
