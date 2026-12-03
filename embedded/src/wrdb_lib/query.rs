use crate::wrdb_lib::command::PaginationMetadata;
use crate::wrdb_lib::core::storage_format::{DocumentMap, DocumentValue};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::io::{Error, ErrorKind, Result};

use super::pointer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderDirection {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryModifiers {
    pub order_by: Option<String>,
    pub order_direction: Option<OrderDirection>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub cursor: Option<String>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
}

pub(crate) const DEFAULT_PAGE_SIZE: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QueryRecords {
    pub(crate) records: Vec<DocumentValue>,
    pub(crate) pagination: Option<PaginationMetadata>,
}

#[derive(Debug, Serialize, Deserialize)]
struct QueryCursor {
    order_by: String,
    order_direction: OrderDirection,
    id: String,
}

enum SortableValue<'a> {
    Bool(bool),
    Number(f64),
    String(&'a str),
}

#[derive(Clone, Copy)]
enum SortableType {
    Bool,
    Number,
    String,
}

impl SortableValue<'_> {
    fn compare_same_type(&self, other: Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Bool(left), Self::Bool(right)) => Some(left.cmp(&right)),
            (Self::Number(left), Self::Number(right)) => left.partial_cmp(&right),
            (Self::String(left), Self::String(right)) => Some(left.cmp(&right)),
            _ => None,
        }
    }
}

pub(crate) fn filter_map(filter: &DocumentValue) -> Result<&DocumentMap> {
    let map = filter
        .as_object()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Filter root must be a JSON object"))?;
    validate_filter_map(map)?;
    Ok(map)
}

fn validate_filter_map(map: &DocumentMap) -> Result<()> {
    for (key, val) in map {
        if key == "$in" {
            if !val.is_array() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "$in operator requires a JSON array payload",
                ));
            }
        } else if key.starts_with('$') {
            match key.as_str() {
                "$gt" | "$gte" | "$lt" | "$lte" | "$eq" | "$ne" | "$in" => {}
                _ => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("Unknown query operator: {key}"),
                    ));
                }
            }
        }
        if let DocumentValue::Object(nested) = val {
            validate_filter_map(nested)?;
        }
    }
    Ok(())
}

pub(crate) fn resolve_field_path<'a>(
    value: &'a DocumentValue,
    field_path: &str,
) -> Option<&'a DocumentValue> {
    field_path
        .split('.')
        .try_fold(value, |current, segment| current.as_object()?.get(segment))
}

pub(crate) fn record_matches_filter(
    record: &DocumentValue,
    filter_map: &DocumentMap,
    drawer_namespace: Option<&str>,
) -> bool {
    let DocumentValue::Object(_) = record else {
        return false;
    };

    filter_map.iter().all(|(field_name, expected_value)| {
        resolve_field_path(record, field_name).is_some_and(|actual_value| {
            field_matches_filter(field_name, actual_value, expected_value, drawer_namespace)
        })
    })
}

fn field_matches_filter(
    field_name: &str,
    actual_value: &DocumentValue,
    expected_value: &DocumentValue,
    drawer_namespace: Option<&str>,
) -> bool {
    match expected_value {
        DocumentValue::String(expected_string) => actual_value
            .as_str()
            .is_some_and(|actual_string| matches_string_filter(actual_string, expected_string)),
        DocumentValue::Object(expected_map) => {
            if expected_map.keys().any(|key| key.starts_with('$')) {
                return scalar_matches_operator_filter(
                    field_name,
                    actual_value,
                    expected_map,
                    drawer_namespace,
                );
            }

            if let Some(reference_id) = id_only_reference(expected_map) {
                let relationship_drawer = relationship_drawer_name(field_name);
                let normalized_pointer = pointer::normalize_reference_pointer_for_namespace(
                    &relationship_drawer,
                    reference_id,
                    drawer_namespace,
                );
                return actual_value.as_str() == Some(normalized_pointer.as_str());
            }

            let DocumentValue::Object(actual_map) = actual_value else {
                return false;
            };

            expected_map.iter().all(|(nested_field, nested_expected)| {
                actual_map.get(nested_field).is_some_and(|nested_actual| {
                    field_matches_filter(
                        nested_field,
                        nested_actual,
                        nested_expected,
                        drawer_namespace,
                    )
                })
            })
        }
        DocumentValue::Array(expected_array) => {
            let DocumentValue::Array(actual_array) = actual_value else {
                return false;
            };

            actual_array.len() == expected_array.len()
                && actual_array.iter().zip(expected_array.iter()).all(
                    |(actual_item, expected_item)| {
                        field_matches_filter(
                            field_name,
                            actual_item,
                            expected_item,
                            drawer_namespace,
                        )
                    },
                )
        }
        _ => actual_value == expected_value,
    }
}

fn scalar_matches_operator_filter(
    field_name: &str,
    actual_value: &DocumentValue,
    expected_map: &DocumentMap,
    drawer_namespace: Option<&str>,
) -> bool {
    expected_map.iter().all(|(operator, expected_value)| {
        match operator.as_str() {
            "$in" => {
                let DocumentValue::Array(candidates) = expected_value else {
                    return false;
                };
                candidates.iter().any(|candidate| {
                    candidate_matches_value(field_name, actual_value, candidate, drawer_namespace)
                })
            }
            "$ne" => !values_equal_for_filter(actual_value, expected_value),
            "$gt" => compare_scalar_values(actual_value, expected_value)
                .is_some_and(|ordering| ordering == Ordering::Greater),
            "$gte" => compare_scalar_values(actual_value, expected_value)
                .is_some_and(|ordering| matches!(ordering, Ordering::Greater | Ordering::Equal)),
            "$lt" => compare_scalar_values(actual_value, expected_value)
                .is_some_and(|ordering| ordering == Ordering::Less),
            "$lte" => compare_scalar_values(actual_value, expected_value)
                .is_some_and(|ordering| matches!(ordering, Ordering::Less | Ordering::Equal)),
            "$eq" => values_equal_for_filter(actual_value, expected_value),
            _ => false,
        }
    })
}

fn values_equal_for_filter(actual_value: &DocumentValue, expected_value: &DocumentValue) -> bool {
    match (actual_value, expected_value) {
        (DocumentValue::Binary(actual), DocumentValue::Binary(expected)) => actual == expected,
        _ => compare_scalar_values(actual_value, expected_value)
            .is_some_and(|ordering| ordering == Ordering::Equal),
    }
}

fn candidate_matches_value(
    field_name: &str,
    actual_value: &DocumentValue,
    candidate: &DocumentValue,
    drawer_namespace: Option<&str>,
) -> bool {
    if actual_value == candidate {
        return true;
    }

    let target_drawer = if field_name == "_id" {
        drawer_namespace.unwrap_or("").to_string()
    } else {
        relationship_drawer_name(field_name)
    };

    if let DocumentValue::Object(cand_map) = candidate {
        if let Some(reference_id) = id_only_reference(cand_map) {
            let normalized_pointer = pointer::normalize_reference_pointer_for_namespace(
                &target_drawer,
                reference_id,
                drawer_namespace,
            );
            return actual_value.as_str() == Some(normalized_pointer.as_str());
        }
    }

    if let (DocumentValue::String(actual_str), DocumentValue::String(cand_str)) =
        (actual_value, candidate)
    {
        if matches_string_filter(actual_str, cand_str) {
            return true;
        }

        let cand_clean_id = pointer::try_parse_pointer(cand_str)
            .map(|(_, id)| id)
            .unwrap_or_else(|| cand_str.clone());
        let actual_clean_id = pointer::try_parse_pointer(actual_str)
            .map(|(_, id)| id)
            .unwrap_or_else(|| actual_str.clone());

        if actual_clean_id == cand_clean_id {
            return true;
        }

        let normalized_cand = pointer::normalize_reference_pointer_for_namespace(
            &target_drawer,
            cand_str,
            drawer_namespace,
        );
        let normalized_actual = pointer::normalize_reference_pointer_for_namespace(
            &target_drawer,
            actual_str,
            drawer_namespace,
        );
        return normalized_actual == normalized_cand;
    }

    values_equal_for_filter(actual_value, candidate)
}

fn compare_scalar_values(
    actual_value: &DocumentValue,
    expected_value: &DocumentValue,
) -> Option<Ordering> {
    match (actual_value, expected_value) {
        (DocumentValue::Null, DocumentValue::Null) => Some(Ordering::Equal),
        (DocumentValue::Bool(actual), DocumentValue::Bool(expected)) => Some(actual.cmp(expected)),
        (DocumentValue::Int64(actual), DocumentValue::Int64(expected)) => {
            Some(actual.cmp(expected))
        }
        (DocumentValue::UInt64(actual), DocumentValue::UInt64(expected)) => {
            Some(actual.cmp(expected))
        }
        (DocumentValue::Int64(actual), DocumentValue::UInt64(expected)) => {
            if *actual < 0 {
                Some(Ordering::Less)
            } else {
                Some((*actual as u64).cmp(expected))
            }
        }
        (DocumentValue::UInt64(actual), DocumentValue::Int64(expected)) => {
            if *expected < 0 {
                Some(Ordering::Greater)
            } else {
                Some(actual.cmp(&(*expected as u64)))
            }
        }
        (actual, expected) if actual.is_number() && expected.is_number() => {
            actual.as_f64()?.partial_cmp(&expected.as_f64()?)
        }
        (DocumentValue::String(actual), DocumentValue::String(expected)) => {
            Some(actual.cmp(expected))
        }
        _ => None,
    }
}

pub(crate) fn matches_string_filter(actual_value: &str, expected_filter: &str) -> bool {
    if !expected_filter.contains('%') {
        return actual_value == expected_filter;
    }

    let actual_bytes = actual_value.as_bytes();
    let filter_bytes = expected_filter.as_bytes();
    let mut actual_index = 0usize;
    let mut filter_index = 0usize;
    let mut wildcard_index = None;
    let mut wildcard_match_start = 0usize;

    while actual_index < actual_bytes.len() {
        if filter_index < filter_bytes.len()
            && filter_bytes[filter_index] == actual_bytes[actual_index]
        {
            actual_index += 1;
            filter_index += 1;
        } else if filter_index < filter_bytes.len() && filter_bytes[filter_index] == b'%' {
            wildcard_index = Some(filter_index);
            filter_index += 1;
            wildcard_match_start = actual_index;
        } else if let Some(last_wildcard_index) = wildcard_index {
            filter_index = last_wildcard_index + 1;
            wildcard_match_start += 1;
            actual_index = wildcard_match_start;
        } else {
            return false;
        }
    }

    while filter_index < filter_bytes.len() && filter_bytes[filter_index] == b'%' {
        filter_index += 1;
    }

    filter_index == filter_bytes.len()
}

pub(crate) fn apply_query_modifiers(
    records: &mut Vec<DocumentValue>,
    modifiers: Option<&QueryModifiers>,
) -> Result<Option<PaginationMetadata>> {
    let Some(modifiers) = modifiers else {
        return Ok(None);
    };

    if let Some(order_by) = modifiers.order_by.as_deref() {
        let direction = modifiers
            .order_direction
            .unwrap_or(OrderDirection::Ascending);
        let sort_type = sort_type_for_records(records, order_by);
        records.sort_by(|left, right| {
            compare_records_by_field(left, right, order_by, direction, sort_type)
        });
    }

    if modifiers.cursor.is_some() || modifiers.page.is_some() || modifiers.page_size.is_some() {
        return apply_cursor_or_page_pagination(records, modifiers);
    }

    let offset = modifiers.offset.unwrap_or(0);
    if offset > 0 {
        if offset >= records.len() {
            records.clear();
        } else {
            records.drain(0..offset);
        }
    }

    if let Some(limit) = modifiers.limit {
        records.truncate(limit);
    }

    Ok(None)
}

fn apply_cursor_or_page_pagination(
    records: &mut Vec<DocumentValue>,
    modifiers: &QueryModifiers,
) -> Result<Option<PaginationMetadata>> {
    if modifiers.limit.is_some() || modifiers.offset.is_some() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "cursor and page pagination cannot be combined with limit or offset",
        ));
    }

    let order_by = modifiers.order_by.as_deref().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "cursor and page pagination require an order_by option",
        )
    })?;
    let order_direction = modifiers
        .order_direction
        .unwrap_or(OrderDirection::Ascending);
    let page_size = modifiers.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if page_size == 0 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "page_size must be greater than zero",
        ));
    }

    let (start, page) = if let Some(raw_cursor) = modifiers.cursor.as_deref() {
        if modifiers.page.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cursor pagination cannot be combined with page",
            ));
        }
        let cursor = serde_json::from_str::<QueryCursor>(raw_cursor).map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                "cursor must be a valid Wardrobe pagination cursor",
            )
        })?;
        if cursor.order_by != order_by || cursor.order_direction != order_direction {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cursor ordering does not match the requested order_by and order_direction",
            ));
        }
        let cursor_index = records
            .iter()
            .position(|record| record_id(record).is_some_and(|id| id == cursor.id))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "cursor record is not present in the query result",
                )
            })?;
        (cursor_index + 1, None)
    } else {
        let page = modifiers.page.unwrap_or(1);
        if page == 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "page must be greater than zero",
            ));
        }
        let start = page
            .checked_sub(1)
            .and_then(|page_index| page_index.checked_mul(page_size))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "page and page_size exceed the supported range",
                )
            })?;
        (start, Some(page))
    };

    let mut page_records = if start >= records.len() {
        Vec::new()
    } else {
        records.drain(start..).collect()
    };
    let has_more = page_records.len() > page_size;
    page_records.truncate(page_size);
    let next_cursor = if has_more {
        let last_record = page_records.last().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                "pagination produced no record for a non-empty page",
            )
        })?;
        Some(encode_cursor(last_record, order_by, order_direction)?)
    } else {
        None
    };
    *records = page_records;

    Ok(Some(PaginationMetadata {
        next_cursor,
        has_more,
        page,
        page_size,
    }))
}

fn encode_cursor(
    record: &DocumentValue,
    order_by: &str,
    order_direction: OrderDirection,
) -> Result<String> {
    let id = record_id(record).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "cursor pagination requires every record to have a string _id",
        )
    })?;
    serde_json::to_string(&QueryCursor {
        order_by: order_by.to_string(),
        order_direction,
        id: id.to_string(),
    })
    .map_err(|_| Error::new(ErrorKind::InvalidData, "failed to encode pagination cursor"))
}

fn record_id(record: &DocumentValue) -> Option<&str> {
    record.get("_id").and_then(DocumentValue::as_str)
}

fn compare_records_by_field(
    left: &DocumentValue,
    right: &DocumentValue,
    field_name: &str,
    direction: OrderDirection,
    sort_type: Option<SortableType>,
) -> Ordering {
    let field_ordering = match sort_type {
        Some(sort_type) => match (
            resolve_field_path(left, field_name).and_then(|value| sortable_value(value, sort_type)),
            resolve_field_path(right, field_name)
                .and_then(|value| sortable_value(value, sort_type)),
        ) {
        (Some(left_sortable), Some(right_sortable)) => {
            match left_sortable.compare_same_type(right_sortable) {
                Some(ordering) => match direction {
                    OrderDirection::Ascending => ordering,
                    OrderDirection::Descending => ordering.reverse(),
                },
                None => Ordering::Equal,
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
        },
        None => Ordering::Equal,
    };

    if field_ordering == Ordering::Equal {
        compare_records_by_id(left, right, direction)
    } else {
        field_ordering
    }
}

fn compare_records_by_id(
    left: &DocumentValue,
    right: &DocumentValue,
    direction: OrderDirection,
) -> Ordering {
    let ordering = match (record_id(left), record_id(right)) {
        (Some(left_id), Some(right_id)) => left_id.cmp(right_id),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    match direction {
        OrderDirection::Ascending => ordering,
        OrderDirection::Descending => ordering.reverse(),
    }
}

fn sort_type_for_records(records: &[DocumentValue], field_name: &str) -> Option<SortableType> {
    records.iter().find_map(|record| {
        resolve_field_path(record, field_name).and_then(|value| match value {
            DocumentValue::Bool(_) => Some(SortableType::Bool),
            DocumentValue::Int64(_) | DocumentValue::UInt64(_) | DocumentValue::Double(_) => {
                Some(SortableType::Number)
            }
            DocumentValue::String(_) => Some(SortableType::String),
            _ => None,
        })
    })
}

fn sortable_value(value: &DocumentValue, sort_type: SortableType) -> Option<SortableValue<'_>> {
    match (value, sort_type) {
        (DocumentValue::Bool(value), SortableType::Bool) => Some(SortableValue::Bool(*value)),
        (value, SortableType::Number) if value.is_number() => {
            value.as_f64().map(SortableValue::Number)
        }
        (DocumentValue::String(value), SortableType::String) => {
            Some(SortableValue::String(value))
        }
        _ => None,
    }
}

pub(crate) fn id_only_reference(map: &DocumentMap) -> Option<&str> {
    if map.len() == 1 {
        map.get("_id").and_then(|value| value.as_str())
    } else {
        None
    }
}

fn relationship_drawer_name(field_name: &str) -> String {
    if let Some(stem) = field_name.strip_suffix("ies") {
        return format!("{}y", stem);
    }

    if field_name.ends_with('s') && !field_name.ends_with("ss") {
        return field_name
            .strip_suffix('s')
            .unwrap_or(field_name)
            .to_string();
    }

    field_name.to_string()
}

pub(crate) fn apply_projection(records: &mut [DocumentValue], projection: &[String]) {
    if projection.is_empty() {
        return;
    }
    for record in records {
        prune_value_with_projection(record, "", projection);
    }
}

fn prune_value_with_projection(value: &mut DocumentValue, prefix: &str, projection: &[String]) {
    match value {
        DocumentValue::Object(map) => {
            let is_exclusion = projection.iter().any(|p| p.starts_with('-') || p.starts_with('!'));

            if is_exclusion {
                let excluded_paths: Vec<&str> = projection
                    .iter()
                    .filter_map(|p| p.strip_prefix('-').or_else(|| p.strip_prefix('!')))
                    .map(|p| p.trim())
                    .collect();

                map.retain(|key, child_value| {
                    let path = if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    if excluded_paths.iter().any(|&e| e == path) {
                        return false;
                    }
                    if excluded_paths.iter().any(|&e| e.starts_with(&format!("{path}."))) {
                        prune_value_with_projection(child_value, &path, projection);
                    }
                    true
                });
            } else {
                map.retain(|key, child_value| {
                    let path = if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };

                    if prefix.is_empty() && key == "_id" {
                        return true;
                    }

                    if projection.iter().any(|p| p == &path) {
                        return true;
                    }

                    let is_parent_of_projection =
                        projection.iter().any(|p| p.starts_with(&format!("{path}.")));
                    if is_parent_of_projection {
                        prune_value_with_projection(child_value, &path, projection);
                        return true;
                    }

                    let is_child_of_projection =
                        projection.iter().any(|p| path.starts_with(&format!("{p}.")));
                    if is_child_of_projection {
                        return true;
                    }

                    false
                });
            }
        }
        DocumentValue::Array(arr) => {
            for item in arr {
                prune_value_with_projection(item, prefix, projection);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fixed_field_paths_resolve_nested_objects_and_filters() {
        let record = DocumentValue::from(json!({
            "_id": "hero",
            "attributes": {"strength": 18}
        }));
        let filter = DocumentValue::from(json!({"attributes.strength": 18}));

        assert_eq!(
            resolve_field_path(&record, "attributes.strength"),
            Some(&DocumentValue::from(18))
        );
        assert!(resolve_field_path(&record, "attributes.dexterity").is_none());
        assert!(record_matches_filter(
            &record,
            filter.as_object().expect("filter"),
            None
        ));
    }

    #[test]
    fn query_modifiers_sort_by_fixed_field_paths() {
        let mut records = vec![
            DocumentValue::from(json!({"_id": "weak", "attributes": {"strength": 8}})),
            DocumentValue::from(json!({"_id": "strong", "attributes": {"strength": 18}})),
            DocumentValue::from(json!({"_id": "missing", "attributes": {}})),
        ];
        let modifiers = QueryModifiers {
            order_by: Some("attributes.strength".to_string()),
            order_direction: Some(OrderDirection::Descending),
            limit: None,
            offset: None,
            ..QueryModifiers::default()
        };

        apply_query_modifiers(&mut records, Some(&modifiers))
            .expect("modifiers should apply");

        assert_eq!(records[0]["_id"], "strong");
        assert_eq!(records[1]["_id"], "weak");
        assert_eq!(records[2]["_id"], "missing");
    }

    #[test]
    fn filters_cover_nested_objects_arrays_references_and_scalar_operators() {
        let record = DocumentValue::from(json!({
            "_id": "hero",
            "name": "Bob the Brave",
            "level": 7,
            "guild": "@guild:heroes",
            "attributes": {"strength": 18},
            "tags": ["hero", "fighter"]
        }));

        for filter in [
            json!({"name": "Bob%"}),
            json!({"name": "%Brave"}),
            json!({"name": "%the%"}),
            json!({"level": {"$gte": 7, "$lt": 8}}),
            json!({"guild": {"_id": "heroes"}}),
            json!({"attributes": {"strength": 18}}),
            json!({"tags": ["hero", "fighter"]}),
        ] {
            let filter = DocumentValue::from(filter);
            assert!(record_matches_filter(
                &record,
                filter.as_object().expect("filter"),
                None
            ));
        }

        for filter in [
            json!({"name": "Alice%"}),
            json!({"level": {"$gt": 7}}),
            json!({"level": {"$unknown": 7}}),
            json!({"attributes": {"strength": 10}}),
            json!({"tags": ["hero"]}),
            json!({"missing": true}),
        ] {
            let filter = DocumentValue::from(filter);
            assert!(!record_matches_filter(
                &record,
                filter.as_object().expect("filter"),
                None
            ));
        }
        let empty = DocumentValue::from(json!({}));
        assert!(!record_matches_filter(
            &DocumentValue::from("not an object"),
            empty.as_object().expect("filter"),
            None
        ));
    }

    #[test]
    fn query_modifiers_cover_bool_string_pagination_and_empty_results() {
        let mut bool_records = vec![
            DocumentValue::from(json!({"_id": "false", "active": false})),
            DocumentValue::from(json!({"_id": "true", "active": true})),
        ];
        apply_query_modifiers(
            &mut bool_records,
            Some(&QueryModifiers {
                order_by: Some("active".to_string()),
                order_direction: None,
                limit: Some(1),
                offset: Some(1),
                ..QueryModifiers::default()
            }),
        )
        .expect("modifiers should apply");
        assert_eq!(
            bool_records,
            vec![DocumentValue::from(json!({"_id": "true", "active": true}))]
        );

        let mut string_records = vec![
            DocumentValue::from(json!({"_id": "b", "name": "Beta"})),
            DocumentValue::from(json!({"_id": "a", "name": "Alpha"})),
        ];
        apply_query_modifiers(
            &mut string_records,
            Some(&QueryModifiers {
                order_by: Some("name".to_string()),
                order_direction: None,
                limit: None,
                offset: None,
                ..QueryModifiers::default()
            }),
        )
        .expect("modifiers should apply");
        assert_eq!(string_records[0]["_id"], "a");

        apply_query_modifiers(
            &mut string_records,
            Some(&QueryModifiers {
                order_by: None,
                order_direction: None,
                limit: None,
                offset: Some(10),
                ..QueryModifiers::default()
            }),
        )
        .expect("modifiers should apply");
        assert!(string_records.is_empty());
        apply_query_modifiers(&mut string_records, None).expect("no modifiers should apply");
    }
}
