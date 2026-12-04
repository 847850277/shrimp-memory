use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, LocalResult, NaiveDateTime, TimeZone, Utc};
use uuid::Uuid;

/// 东八区偏移量，统一用于 MySQL `DATETIME(6)` 的写入和读取。
fn east_8_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 60 * 60).expect("valid east-8 offset")
}

/// 将 `DateTime<Utc>` 转换为东八区后，再格式化为 MySQL `DATETIME(6)` 可接受的字符串。
pub(crate) fn format_mysql_datetime(value: DateTime<Utc>) -> String {
    value
        .with_timezone(&east_8_offset())
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

/// 将 MySQL 中按东八区保存的 `DATETIME(6)` 字符串恢复为 `DateTime<Utc>`。
pub(crate) fn parse_mysql_datetime_from_east8(value: &str) -> Result<DateTime<Utc>> {
    let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .with_context(|| format!("failed to parse MySQL datetime: {value}"))?;

    match east_8_offset().from_local_datetime(&naive) {
        LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
        LocalResult::Ambiguous(_, _) => Err(anyhow::anyhow!(
            "ambiguous east-8 datetime while reading MySQL value: {value}"
        )),
        LocalResult::None => Err(anyhow::anyhow!(
            "invalid east-8 datetime while reading MySQL value: {value}"
        )),
    }
}

/// 将可空 MySQL `DATETIME(6)` 字符串恢复为 `Option<DateTime<Utc>>`。
///
/// 早期数据里可能把可空时间写成空字符串而不是 SQL NULL，这里统一兼容成 None。
pub(super) fn parse_optional_mysql_datetime_from_east8(
    value: Option<&str>,
    field_name: &str,
) -> Result<Option<DateTime<Utc>>> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            parse_mysql_datetime_from_east8(value)
                .with_context(|| format!("failed to parse {field_name}: {value}"))
        })
        .transpose()
}

/// 将可空 UUID 字符串恢复为 `Option<Uuid>`。
///
/// 早期数据里可能把未绑定关系写成空字符串而不是 SQL NULL，这里统一兼容成 None。
pub(super) fn parse_optional_uuid(value: Option<&str>, field_name: &str) -> Result<Option<Uuid>> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            Uuid::parse_str(value).with_context(|| format!("failed to parse {field_name}: {value}"))
        })
        .transpose()
}

/// rbdc-mysql may decode nullable VARCHAR/BLOB values as empty strings/bytes.
/// Decode text first: UUID's byte visitor expects 16 raw bytes, not UUID text.
pub(crate) fn deserialize_optional_uuid<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    parse_optional_uuid(value.as_deref(), "optional UUID").map_err(serde::de::Error::custom)
}
