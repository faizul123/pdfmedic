//! Machine description of the command line, built from the live clap definition so it cannot
//! drift from `--help`; plus shell completions and the man page.

use crate::exit::EXIT_CODES;
use clap::{Arg, ArgAction, Command, ValueHint};
use std::any::TypeId;
use std::path::PathBuf;
use serde_json::{json, Value};

/// Bump when the shape of `describe` output changes incompatibly.
pub const SCHEMA_VERSION: u32 = 1;

fn value_type(a: &Arg) -> &'static str {
    if !a.get_action().takes_values() {
        return "bool";
    }
    if !a.get_possible_values().is_empty() {
        return "enum";
    }
    let id = a.get_value_parser().type_id();
    let is = |t: TypeId| id == t;
    if is(TypeId::of::<PathBuf>()) || matches!(a.get_value_hint(), ValueHint::AnyPath | ValueHint::FilePath | ValueHint::DirPath) {
        "path"
    } else if is(TypeId::of::<f32>()) || is(TypeId::of::<f64>()) {
        "number"
    } else if [TypeId::of::<usize>(), TypeId::of::<u8>(), TypeId::of::<u16>(), TypeId::of::<u32>(), TypeId::of::<u64>(), TypeId::of::<i32>(), TypeId::of::<i64>()]
        .into_iter()
        .any(is)
    {
        "integer"
    } else {
        "string"
    }
}

fn describe_arg(a: &Arg) -> Value {
    let kind = if a.is_positional() {
        "positional"
    } else if a.get_action().takes_values() {
        "option"
    } else {
        "flag"
    };
    let mut defaults: Vec<String> = a.get_default_values().iter().map(|d| d.to_string_lossy().into_owned()).collect();
    if let Some(d) = a.get_value_delimiter() {
        defaults = defaults.iter().flat_map(|v| v.split(d).map(str::to_string).collect::<Vec<_>>()).collect();
    }
    let values: Vec<String> =
        a.get_possible_values().iter().filter(|v| !v.is_hide_set()).map(|v| v.get_name().to_string()).collect();
    let repeatable = matches!(a.get_action(), ArgAction::Append | ArgAction::Count)
        || a.get_value_delimiter().is_some()
        || a.get_num_args().is_some_and(|r| r.max_values() > 1);
    json!({
        "id": a.get_id().as_str(),
        "kind": kind,
        "long": a.get_long(),
        "short": a.get_short().map(|c| c.to_string()),
        "type": value_type(a),
        "value_name": a.get_value_names().and_then(|v| v.first()).map(|s| s.to_string()),
        "required": a.is_required_set(),
        "repeatable": repeatable,
        "delimiter": a.get_value_delimiter().map(|c| c.to_string()),
        "default": if defaults.is_empty() { Value::Null } else if repeatable { json!(defaults) } else { json!(defaults[0]) },
        "env": a.get_env().map(|e| e.to_string_lossy().into_owned()),
        "values": if values.is_empty() || kind == "flag" { Value::Null } else { json!(values) },
        "secret": a.is_hide_env_values_set(),
        "group": a.get_help_heading(),
        "help": a.get_help().map(|h| h.to_string()),
    })
}

fn describe_cmd(c: &Command, global: &mut Vec<Value>, top: bool) -> Value {
    let args: Vec<Value> = c
        .get_arguments()
        .filter(|a| !matches!(a.get_id().as_str(), "help" | "version"))
        .filter(|a| {
            if a.is_global_set() {
                if top {
                    global.push(describe_arg(a));
                }
                false
            } else {
                true
            }
        })
        .map(describe_arg)
        .collect();
    let subs: Vec<Value> =
        c.get_subcommands().filter(|s| !s.is_hide_set()).map(|s| describe_cmd(s, global, false)).collect();
    json!({
        "name": c.get_name(),
        "about": c.get_about().map(|s| s.to_string()),
        "arguments": args,
        "subcommands": subs,
    })
}

/// Full description of the CLI as JSON.
pub fn describe(root: &Command) -> Value {
    let mut global = Vec::new();
    let tree = describe_cmd(root, &mut global, true);
    json!({
        "schema_version": SCHEMA_VERSION,
        "name": root.get_name(),
        "version": root.get_version(),
        "about": root.get_about().map(|s| s.to_string()),
        "description": root.get_long_about().map(|s| s.to_string()),
        "global_options": global,
        "commands": tree["subcommands"],
        "exit_codes": EXIT_CODES.iter().map(|(c, n, m)| json!({"code": c, "name": n, "meaning": m})).collect::<Vec<_>>(),
        "result": {
            "stdout_with_message_format_json": "one JSON object per invocation: {\"ok\": true, \"command\": ..., ...} or {\"ok\": false, \"error\": {\"kind\", \"exit_code\", \"message\"}}",
            "run_outputs": ["<out>/<pdf-stem>.json", "<out>/<pdf-stem>.md", "<out>/assets/ (with --save-images)"],
        },
        "stdin": false,
    })
}

pub fn completions(root: &mut Command, shell: clap_complete::Shell) -> String {
    let mut buf = Vec::new();
    clap_complete::generate(shell, root, "pdfmedic", &mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Man page for the whole tool, or for one subcommand (`pdfmedic-run(1)`).
pub fn man(mut root: Command, sub: Option<&str>) -> Result<Vec<u8>, String> {
    root.build();
    let cmd = match sub {
        None => root,
        Some(name) => {
            let c = root
                .get_subcommands()
                .find(|c| c.get_name() == name && !c.is_hide_set())
                .ok_or_else(|| format!("no such command `{name}`"))?
                .clone();
            // clap wants 'static names; this runs once per process.
            let full: &'static str = Box::leak(format!("pdfmedic-{name}").into_boxed_str());
            c.name(full).bin_name(format!("pdfmedic {name}"))
        }
    };
    let mut buf = Vec::new();
    clap_mangen::Man::new(cmd).render(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}
