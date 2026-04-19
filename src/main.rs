use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use clap::{Parser, Subcommand};
use nibarchive::{ClassName, NIBArchive, Object, Value, ValueVariant};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nib-tool", about = "NIB archive decompiler/compiler")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Decompile a .nib file into JSON
    #[command(short_flag = 'd')]
    D {
        /// Input .nib file
        input: PathBuf,
        /// Output .json file (defaults to <input>.json)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Compile a JSON file back into .nib
    #[command(short_flag = 'e')]
    E {
        /// Input .json file
        input: PathBuf,
        /// Output .nib file (defaults to <input>.nib)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

// ── JSON schema ──────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
struct NibJson {
    format_version: u32,
    coder_version: u32,
    class_names: Vec<ClassNameJson>,
    keys: Vec<String>,
    objects: Vec<ObjectJson>,
}

#[derive(Serialize, Deserialize)]
struct ClassNameJson {
    name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fallback_classes: Vec<i32>,
}

#[derive(Serialize, Deserialize)]
struct ObjectJson {
    class: String,
    values: Vec<ValueJson>,
}

#[derive(Serialize, Deserialize)]
struct ValueJson {
    key: String,
    #[serde(rename = "type")]
    value_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    /// Informational annotation; ignored during compilation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

fn is_printable_utf8(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().all(|c| !c.is_control() || c == '\n' || c == '\r' || c == '\t'),
        Err(_) => false,
    }
}

// ── Decompile: NIB -> JSON ───────────────────────────────────────────

fn decompile(input: &PathBuf, output: &PathBuf) -> Result<()> {
    let archive =
        NIBArchive::from_file(input).with_context(|| format!("Failed to read {}", input.display()))?;

    let class_names: Vec<ClassNameJson> = archive
        .class_names()
        .iter()
        .map(|cn| ClassNameJson {
            name: cn.name().to_string(),
            fallback_classes: cn.fallback_classes_indeces().to_vec(),
        })
        .collect();

    let keys: Vec<String> = archive.keys().to_vec();

    let obj_summaries: Vec<Option<String>> = archive
        .objects()
        .iter()
        .enumerate()
        .map(|(i, obj)| {
            let cn = archive
                .class_names()
                .get(obj.class_name_index() as usize)
                .map(|c| c.name())
                .unwrap_or("?");

            let v_start = obj.values_index() as usize;
            let v_end = v_start + obj.value_count() as usize;
            let vals = &archive.values()[v_start..v_end];

            extract_inline_preview(cn, vals, archive.keys()).map(|preview| format!("#{i} {cn} {preview}"))
        })
        .collect();

    let objects: Vec<ObjectJson> = archive
        .objects()
        .iter()
        .map(|obj| {
            let class = archive
                .class_names()
                .get(obj.class_name_index() as usize)
                .map(|c| c.name().to_string())
                .unwrap_or_else(|| format!("__unknown_class_{}", obj.class_name_index()));

            let v_start = obj.values_index() as usize;
            let v_end = v_start + obj.value_count() as usize;
            let obj_values = &archive.values()[v_start..v_end];

            let values = obj_values
                .iter()
                .map(|val| {
                    let key = archive
                        .keys()
                        .get(val.key_index() as usize)
                        .cloned()
                        .unwrap_or_else(|| format!("__unknown_key_{}", val.key_index()));
                    let (value_type, mut value, encoding) = variant_to_json(val.value());
                    if key == "NSKeyEquivModMask" {
                        if let Some(n) = value.as_ref().and_then(|v| v.as_i64()) {
                            value = Some(serde_json::json!(decode_modifier_mask(n)));
                        }
                    }
                    let hint = match val.value() {
                        ValueVariant::ObjectRef(id) => obj_summaries
                            .get(*id as usize)
                            .and_then(|s| s.clone()),
                        _ => None,
                    };
                    ValueJson {
                        key,
                        value_type,
                        value,
                        encoding,
                        hint,
                    }
                })
                .collect();

            ObjectJson { class, values }
        })
        .collect();

    let nib_json = NibJson {
        format_version: archive.format_version(),
        coder_version: archive.coder_version(),
        class_names,
        keys,
        objects,
    };

    let json_str = serde_json::to_string_pretty(&nib_json)?;
    std::fs::write(output, &json_str)
        .with_context(|| format!("Failed to write {}", output.display()))?;

    eprintln!(
        "Decompiled {} -> {} ({} objects, {} keys, {} classes)",
        input.display(),
        output.display(),
        nib_json.objects.len(),
        nib_json.keys.len(),
        nib_json.class_names.len(),
    );
    Ok(())
}

/// For common classes like NSString/NSMutableString, extract the string content
/// for a compact inline preview. Returns None for other classes.
fn extract_inline_preview(class_name: &str, vals: &[Value], keys: &[String]) -> Option<String> {
    match class_name {
        "NSString" | "NSMutableString" | "NSLocalizableString" => {
            for val in vals {
                let key = keys.get(val.key_index() as usize).map(|k| k.as_str());
                if key == Some("NS.bytes") {
                    if let ValueVariant::Data(bytes) = val.value() {
                        if let Ok(s) = std::str::from_utf8(bytes) {
                            let truncated = if s.len() > 60 { &s[..60] } else { s };
                            return Some(truncated.to_string());
                        }
                    }
                }
            }
            None
        }
        "NSNumber" => {
            for val in vals {
                let key = keys.get(val.key_index() as usize).map(|k| k.as_str());
                if key == Some("NS.intval") {
                    match val.value() {
                        ValueVariant::Int8(n) => return Some(n.to_string()),
                        ValueVariant::Int16(n) => return Some(n.to_string()),
                        ValueVariant::Int32(n) => return Some(n.to_string()),
                        ValueVariant::Int64(n) => return Some(n.to_string()),
                        _ => {}
                    }
                }
                if key == Some("NS.dblval") {
                    if let ValueVariant::Double(n) = val.value() {
                        return Some(format!("{n}"));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

// ── NSEventModifierFlags ─────────────────────────────────────────────

const MODIFIER_FLAGS: &[(i64, &str)] = &[
    (1 << 16, "Caps"),
    (1 << 17, "Shift"),
    (1 << 18, "Ctrl"),
    (1 << 19, "Opt"),
    (1 << 20, "Cmd"),
    (1 << 21, "Num"),
    (1 << 22, "Help"),
    (1 << 23, "Fn"),
];

fn decode_modifier_mask(mask: i64) -> String {
    let parts: Vec<&str> = MODIFIER_FLAGS
        .iter()
        .filter(|(bit, _)| mask & bit != 0)
        .map(|(_, name)| *name)
        .collect();

    if parts.is_empty() {
        "None".into()
    } else {
        parts.join("+")
    }
}

fn encode_modifier_mask(s: &str) -> Result<i64> {
    if s == "None" {
        return Ok(0);
    }
    let mut mask: i64 = 0;
    for part in s.split('+') {
        let part = part.trim();
        let bit = MODIFIER_FLAGS
            .iter()
            .find(|(_, name)| name.eq_ignore_ascii_case(part))
            .map(|(bit, _)| *bit)
            .with_context(|| format!("Unknown modifier flag: '{part}'"))?;
        mask |= bit;
    }
    Ok(mask)
}

/// Returns (type_name, value, encoding).
/// For Data: if bytes are printable UTF-8, encoding is None (plain text);
/// otherwise encoding is Some("base64").
fn variant_to_json(v: &ValueVariant) -> (String, Option<serde_json::Value>, Option<String>) {
    match v {
        ValueVariant::Int8(n) => ("Int8".into(), Some(serde_json::json!(*n)), None),
        ValueVariant::Int16(n) => ("Int16".into(), Some(serde_json::json!(*n)), None),
        ValueVariant::Int32(n) => ("Int32".into(), Some(serde_json::json!(*n)), None),
        ValueVariant::Int64(n) => ("Int64".into(), Some(serde_json::json!(*n)), None),
        ValueVariant::Bool(b) => ("Bool".into(), Some(serde_json::json!(*b)), None),
        ValueVariant::Float(f) => ("Float".into(), Some(serde_json::json!(*f)), None),
        ValueVariant::Double(d) => ("Double".into(), Some(serde_json::json!(*d)), None),
        ValueVariant::Data(bytes) => {
            if is_printable_utf8(bytes) {
                let s = String::from_utf8(bytes.clone()).unwrap();
                ("Data".into(), Some(serde_json::json!(s)), None)
            } else {
                (
                    "Data".into(),
                    Some(serde_json::json!(BASE64.encode(bytes))),
                    Some("base64".into()),
                )
            }

        }
        ValueVariant::Nil => ("Nil".into(), None, None),
        ValueVariant::ObjectRef(id) => ("ObjectRef".into(), Some(serde_json::json!(*id)), None),
    }

}

// ── Compile: JSON -> NIB ─────────────────────────────────────────────

fn compile(input: &PathBuf, output: &PathBuf) -> Result<()> {
    let json_str = std::fs::read_to_string(input)
        .with_context(|| format!("Failed to read {}", input.display()))?;
    let nib_json: NibJson =
        serde_json::from_str(&json_str).with_context(|| "Failed to parse JSON")?;

    let class_names: Vec<ClassName> = nib_json
        .class_names
        .iter()
        .map(|cn| ClassName::new(cn.name.clone(), cn.fallback_classes.clone()))
        .collect();

    let class_name_map: HashMap<&str, i32> = nib_json
        .class_names
        .iter()
        .enumerate()
        .map(|(i, cn)| (cn.name.as_str(), i as i32))
        .collect();

    let key_map: HashMap<&str, i32> = nib_json
        .keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i as i32))
        .collect();

    let keys: Vec<String> = nib_json.keys.clone();

    let mut objects: Vec<Object> = Vec::with_capacity(nib_json.objects.len());
    let mut values: Vec<Value> = Vec::new();
    let mut values_index: i32 = 0;

    for (obj_idx, obj_json) in nib_json.objects.iter().enumerate() {
        let class_name_index = *class_name_map
            .get(obj_json.class.as_str())
            .with_context(|| {
                format!(
                    "objects[{}]: class '{}' not found in class_names",
                    obj_idx, obj_json.class
                )
            })?;

        let value_count = obj_json.values.len() as i32;
        objects.push(Object::new(class_name_index, values_index, value_count));

        for (val_idx, vj) in obj_json.values.iter().enumerate() {
            let key_index = *key_map.get(vj.key.as_str()).with_context(|| {
                format!(
                    "objects[{}].values[{}]: key '{}' not found in keys",
                    obj_idx, val_idx, vj.key
                )
            })?;
            let variant = if vj.key == "NSKeyEquivModMask" {
                if let Some(s) = vj.value.as_ref().and_then(|v| v.as_str()) {
                    let mask = encode_modifier_mask(s)
                        .with_context(|| format!("objects[{}].values[{}]", obj_idx, val_idx))?;
                    match vj.value_type.as_str() {
                        "Int8" => ValueVariant::Int8(mask as i8),
                        "Int16" => ValueVariant::Int16(mask as i16),
                        "Int32" => ValueVariant::Int32(mask as i32),
                        "Int64" => ValueVariant::Int64(mask),
                        other => bail!("objects[{obj_idx}].values[{val_idx}]: unexpected type '{other}' for NSKeyEquivModMask"),
                    }
                } else {
                    json_to_variant(&vj.value_type, &vj.value, &vj.encoding)
                        .with_context(|| format!("objects[{}].values[{}]", obj_idx, val_idx))?
                }
            } else {
                json_to_variant(&vj.value_type, &vj.value, &vj.encoding)
                    .with_context(|| format!("objects[{}].values[{}]", obj_idx, val_idx))?
            };
            values.push(Value::new(key_index, variant));
        }

        values_index += value_count;
    }

    let mut archive = NIBArchive::new(objects, keys, values, class_names)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    archive.set_format_version(nib_json.format_version);
    archive.set_coder_version(nib_json.coder_version);

    archive
        .to_file(output)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .with_context(|| format!("Failed to write {}", output.display()))?;

    eprintln!("Compiled {} -> {}", input.display(), output.display());
    Ok(())
}

fn json_to_variant(
    type_str: &str,
    value: &Option<serde_json::Value>,
    encoding: &Option<String>,
) -> Result<ValueVariant> {
    match type_str {
        "Nil" => Ok(ValueVariant::Nil),
        "Bool" => {
            let v = value.as_ref().context("Bool value is missing")?;
            Ok(ValueVariant::Bool(v.as_bool().context("Expected boolean")?))
        }
        "Int8" => {
            let v = value.as_ref().context("Int8 value is missing")?;
            let n = v.as_i64().context("Expected integer")?;
            Ok(ValueVariant::Int8(n as i8))
        }
        "Int16" => {
            let v = value.as_ref().context("Int16 value is missing")?;
            let n = v.as_i64().context("Expected integer")?;
            Ok(ValueVariant::Int16(n as i16))
        }
        "Int32" => {
            let v = value.as_ref().context("Int32 value is missing")?;
            let n = v.as_i64().context("Expected integer")?;
            Ok(ValueVariant::Int32(n as i32))
        }
        "Int64" => {
            let v = value.as_ref().context("Int64 value is missing")?;
            let n = v.as_i64().context("Expected integer")?;
            Ok(ValueVariant::Int64(n))
        }
        "Float" => {
            let v = value.as_ref().context("Float value is missing")?;
            let n = v.as_f64().context("Expected number")?;
            Ok(ValueVariant::Float(n as f32))
        }
        "Double" => {
            let v = value.as_ref().context("Double value is missing")?;
            let n = v.as_f64().context("Expected number")?;
            Ok(ValueVariant::Double(n))
        }
        "Data" => {
            let v = value.as_ref().context("Data value is missing")?;
            let s = v.as_str().context("Expected string")?;
            let is_base64 = encoding.as_deref() == Some("base64");
            let bytes = if is_base64 {
                BASE64.decode(s).context("Invalid base64 encoding")?
            } else {
                s.as_bytes().to_vec()
            };
            Ok(ValueVariant::Data(bytes))
        }
        "ObjectRef" => {
            let v = value.as_ref().context("ObjectRef value is missing")?;
            let n = v.as_u64().context("Expected unsigned integer")?;
            Ok(ValueVariant::ObjectRef(n as u32))
        }
        other => bail!("Unknown value type: {other}"),
    }
}

// ── Main ─────────────────────────────────────────────────────────────

fn main() -> Result<()> {
    let cli = Cli::parse();

    match &cli.command {
        Commands::D { input, output } => {
            let out = output.clone().unwrap_or_else(|| input.with_extension("json"));
            decompile(input, &out)
        }
        Commands::E { input, output } => {
            let out = output.clone().unwrap_or_else(|| input.with_extension("nib"));
            compile(input, &out)
        }
    }
}
