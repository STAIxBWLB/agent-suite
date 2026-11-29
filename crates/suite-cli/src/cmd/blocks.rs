use super::{Context, print_report, report, sync::package_path, write_json};
use serde::Serialize;
use std::{fs, io::Read, path::Path};
use suite_catalog::{Result, activate};

#[derive(Serialize)]
struct Block {
    tool: String,
    text: String,
}

pub(super) fn run(context: &Context, json: bool) -> Result<()> {
    let mut blocks = Vec::new();
    for (id, version) in activate::current_versions(&context.store)? {
        let Some(tool) = context.catalog.get(&id) else {
            continue;
        };
        let receipt = context.store.read_receipt(&id, &version)?;
        let block = receipt
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.instruction_block.as_deref())
            .or(tool.instruction_block.as_deref());
        if let Some(block) = block {
            let path = package_path(context, tool, &version, Path::new(block))?;
            if !path.is_file() {
                return Err(format!("{} is not an instruction block file", path.display()).into());
            }
            let mut content = String::new();
            fs::File::open(&path)?
                .take(1024 * 1024 + 1)
                .read_to_string(&mut content)?;
            if content.len() > 1024 * 1024 {
                return Err(format!("{} exceeds 1 MiB", path.display()).into());
            }
            blocks.push(Block {
                tool: id,
                text: content,
            });
        }
    }
    if json {
        return write_json(&blocks);
    }
    let (mut report, color) = report();
    for block in blocks {
        report.section(&block.tool, None);
        report.line(&block.text);
    }
    print_report(&report, color)
}
