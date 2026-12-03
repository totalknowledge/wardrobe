use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use wardrobe_embedded::{AccessMode, Command, WardrobeClient};

#[pyclass]
struct WardrobeEmbeddedEngine {
    client: Option<WardrobeClient>,
}

#[pymethods]
impl WardrobeEmbeddedEngine {
    #[staticmethod]
    #[pyo3(signature = (target, access_mode = "read_write"))]
    fn open(target: String, access_mode: &str) -> PyResult<Self> {
        let mode = access_mode.parse::<AccessMode>().map_err(py_value_error)?;
        let client = WardrobeClient::open_with_mode(target, mode).map_err(py_runtime_error)?;
        Ok(Self {
            client: Some(client),
        })
    }

    fn execute_json(&self, command_json: &str) -> PyResult<String> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Wardrobe client is closed"))?;
        execute(client, parse_command(command_json)?)
    }

    fn close(&mut self) {
        self.client = None;
    }
}

fn py_value_error(error: impl ToString) -> PyErr {
    PyValueError::new_err(error.to_string())
}

fn py_runtime_error(error: impl ToString) -> PyErr {
    PyRuntimeError::new_err(error.to_string())
}

fn parse_command(command_json: &str) -> PyResult<Command> {
    serde_json::from_str(command_json)
        .map_err(|error| py_value_error(format!("Invalid Wardrobe command JSON: {error}")))
}

fn execute(client: &WardrobeClient, command: Command) -> PyResult<String> {
    let result = client.execute_command(command).map_err(py_runtime_error)?;
    serde_json::to_string(&result).map_err(py_runtime_error)
}

#[pyfunction]
fn execute_command_json(target: String, command_json: &str) -> PyResult<String> {
    let command = parse_command(command_json)?;
    let client = WardrobeClient::open(target).map_err(py_runtime_error)?;
    execute(&client, command)
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<WardrobeEmbeddedEngine>()?;
    module.add_function(wrap_pyfunction!(execute_command_json, module)?)?;
    Ok(())
}
