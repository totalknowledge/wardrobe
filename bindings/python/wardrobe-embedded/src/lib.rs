use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyMemoryView, PyString, PyTuple,
};
use std::io::ErrorKind;
use wardrobe_embedded::{AccessMode, Command, DocumentMap, DocumentValue, WardrobeClient};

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

    fn execute_value<'py>(
        &self,
        py: Python<'py>,
        command: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Wardrobe client is closed"))?;
        let parsed = if let Ok(text) = command.cast::<PyString>() {
            Command::from_bytes(text.to_str()?.as_bytes()).map_err(py_value_error)?
        } else if command.is_instance_of::<PyBytes>()
            || command.is_instance_of::<PyByteArray>()
            || command.is_instance_of::<PyMemoryView>()
        {
            let bytes = extract_py_binary(command)?;
            Command::from_bytes(&bytes).map_err(py_value_error)?
        } else {
            let doc_value = py_to_document_value(command)?
                .normalize_extended_json()
                .map_err(py_value_error)?;
            Command::from_document_value(doc_value).map_err(py_value_error)?
        };
        let result = client.execute_command(parsed).map_err(py_runtime_error)?;
        let result_value = result.to_document_value().map_err(py_runtime_error)?;
        document_value_to_py(py, result_value)
    }

    fn execute_bson<'py>(
        &self,
        py: Python<'py>,
        command_bson: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Wardrobe client is closed"))?;
        let bytes = extract_py_binary(command_bson)?;
        let result = client.execute_bson(&bytes).map_err(|error| {
            if error.kind() == ErrorKind::InvalidInput {
                py_value_error(error)
            } else {
                py_runtime_error(error)
            }
        })?;
        Ok(PyBytes::new(py, &result))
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

fn extract_py_binary(obj: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    if let Ok(bytes) = obj.cast::<PyBytes>() {
        return Ok(bytes.as_bytes().to_vec());
    }
    if let Ok(bytearray) = obj.cast::<PyByteArray>() {
        return Ok(bytearray.to_vec());
    }
    if obj.is_instance_of::<PyMemoryView>() {
        let converted = obj.call_method0("tobytes")?;
        let bytes = converted.cast::<PyBytes>()?;
        return Ok(bytes.as_bytes().to_vec());
    }
    Err(PyTypeError::new_err(
        "Expected bytes, bytearray, or memoryview for binary value",
    ))
}

fn py_to_document_value(obj: &Bound<'_, PyAny>) -> PyResult<DocumentValue> {
    if obj.is_none() {
        return Ok(DocumentValue::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(DocumentValue::Bool(obj.extract::<bool>()?));
    }
    if obj.is_instance_of::<PyInt>() {
        if let Ok(signed) = obj.extract::<i64>() {
            return Ok(DocumentValue::Int64(signed));
        }
        if let Ok(unsigned) = obj.extract::<u64>() {
            return Ok(DocumentValue::UInt64(unsigned));
        }
        return Err(PyValueError::new_err("Integer exceeds 64-bit range"));
    }
    if obj.is_instance_of::<PyFloat>() {
        let value = obj.extract::<f64>()?;
        if !value.is_finite() {
            return Err(PyValueError::new_err(
                "Non-finite floating-point value is not supported",
            ));
        }
        return Ok(DocumentValue::Double(value));
    }
    if let Ok(text) = obj.cast::<PyString>() {
        return Ok(DocumentValue::String(text.to_str()?.to_string()));
    }
    if let Ok(bytes) = obj.cast::<PyBytes>() {
        return Ok(DocumentValue::binary(bytes.as_bytes().to_vec()));
    }
    if let Ok(bytearray) = obj.cast::<PyByteArray>() {
        return Ok(DocumentValue::binary(bytearray.to_vec()));
    }
    if obj.is_instance_of::<PyMemoryView>() {
        return Ok(DocumentValue::binary(extract_py_binary(obj)?));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            items.push(py_to_document_value(&item)?);
        }
        return Ok(DocumentValue::Array(items));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            items.push(py_to_document_value(&item)?);
        }
        return Ok(DocumentValue::Array(items));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map = DocumentMap::new();
        for (key, value) in dict.iter() {
            let key_str = key
                .cast::<PyString>()
                .map_err(|_| PyTypeError::new_err("Document keys must be strings"))?
                .to_str()?
                .to_string();
            map.insert(key_str, py_to_document_value(&value)?);
        }
        return Ok(DocumentValue::Object(map));
    }
    Err(PyTypeError::new_err(format!(
        "Unsupported Python value type for Wardrobe document: {}",
        obj.get_type().name()?
    )))
}

fn document_value_to_py<'py>(
    py: Python<'py>,
    value: DocumentValue,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        DocumentValue::Null => Ok(py.None().into_bound(py)),
        DocumentValue::Bool(b) => Ok(PyBool::new(py, b).to_owned().into_any()),
        DocumentValue::Int64(i) => Ok(i.into_pyobject(py)?.into_any()),
        DocumentValue::UInt64(u) => Ok(u.into_pyobject(py)?.into_any()),
        DocumentValue::Double(f) => Ok(f.into_pyobject(py)?.into_any()),
        DocumentValue::String(s) => Ok(PyString::new(py, &s).into_any()),
        DocumentValue::Binary(bin) => Ok(PyBytes::new(py, &bin.bytes).into_any()),
        DocumentValue::Array(items) => {
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                converted.push(document_value_to_py(py, item)?);
            }
            Ok(PyList::new(py, converted)?.into_any())
        }
        DocumentValue::Object(map) => {
            let dict = PyDict::new(py);
            for (key, item) in map {
                dict.set_item(key, document_value_to_py(py, item)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

fn parse_command(command_json: &str) -> PyResult<Command> {
    Command::from_bytes(command_json.as_bytes())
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
