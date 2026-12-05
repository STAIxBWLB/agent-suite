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
    let mut failures = Vec::new();
    for (id, version) in activate::current_versions(&context.store)? {
        let Some(tool) = context.catalog.get(&id) else {
            continue;
        };
        let receipt = match context.store.read_receipt(&id, &version) {
            Ok(receipt) => receipt,
            Err(error) => {
                failures.push(format!("read receipt for {id} {version} at {}: {error}; inspect the receipt or reinstall", context.store.version_dir(&id, &version).join(".suite.json").display()));
                continue;
            }
        };
        let block = receipt
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.instruction_block.as_deref())
            .or(tool.instruction_block.as_deref());
        if let Some(block) = block {
            let loaded = (|| -> Result<String> {
                let path = package_path(context, tool, &version, Path::new(block))?;
                let error_at = |cause: &dyn std::fmt::Display| {
                    format!(
                        "read block {} for {id} {version}: {cause}; correct its package metadata or reinstall",
                        path.display()
                    )
                };
                if !path.is_file() {
                    return Err(error_at(&"expected a regular file").into());
                }
                const LIMIT: usize = 1024 * 1024;
                let mut bytes = Vec::new();
                fs::File::open(&path)
                    .and_then(|file| file.take(LIMIT as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|error| error_at(&error))?;
                if bytes.len() > LIMIT {
                    return Err(error_at(&"exceeds 1 MiB").into());
                }
                Ok(String::from_utf8(bytes).map_err(|error| error_at(&error))?)
            })();
            match loaded {
                Ok(text) => blocks.push(Block { tool: id, text }),
                Err(error) => failures.push(error.to_string()),
            }
        }
    }
    if json {
        write_json(&blocks)?;
    } else {
        let (mut report, color) = report();
        for block in blocks {
            report.section(&block.tool, None);
            report.line(&block.text)?;
        }
        print_report(&report, color)?;
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n").into())
    }
}
