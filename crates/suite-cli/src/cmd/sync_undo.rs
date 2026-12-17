use super::{Context, OwnedReceipts};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

/// Select once for host discovery, refusal reporting and execution.
/// Each result pairs the action label with the server to restore.
pub(super) fn entries<'a>(
    declared: impl Iterator<Item = (&'a str, &'a str)>,
    named: Option<&BTreeSet<&str>>,
    scan: Option<&OwnedReceipts>,
    host: &str,
    files: &[&PathBuf],
    context: &Context,
) -> Vec<(String, String)> {
    // Apply visits tools by ID. Keep the same key for receipt-only entries.
    let mut entries: BTreeMap<_, _> = declared
        .map(|(id, server)| ((id.to_owned(), server.to_owned()), id.to_owned()))
        .collect();
    if let Some(scan) = scan {
        if let Some(tools) = named {
            // Match find_receipt's current-before-legacy lookup. The recorded
            // launcher identifies the tool even if its manifest has changed
            // or its old server name has been reused by a different tool.
            let mut owners = BTreeMap::new();
            for file in files {
                for (name, tool) in scan.entries(host, &[*file], context) {
                    owners.entry(name).or_insert(tool);
                }
            }
            entries.retain(|(id, name), _| {
                !matches!(owners.get(name.as_str()), Some(Some(owner)) if owner != id)
            });
            for (name, tool) in owners {
                if let Some(id) = tool
                    && tools.contains(id.as_str())
                {
                    entries.insert((id.clone(), name.to_owned()), id);
                }
            }
        } else {
            // All-tools undo reports receipt-only entries by server name
            // and also reaches deactivated tools and unknown launchers.
            let known: BTreeSet<_> = entries.keys().map(|(_, name)| name.clone()).collect();
            for (name, tool) in scan.entries(host, files, context) {
                if !known.contains(name) {
                    let id = tool.unwrap_or_else(|| name.to_owned());
                    entries.insert((id, name.to_owned()), name.to_owned());
                }
            }
        }
    }
    let mut ordered: Vec<_> = entries
        .into_iter()
        .rev()
        .map(|((_, server), label)| (label, server))
        .collect();
    if let Some(scan) = scan {
        // A before image matching another receipt's after image was applied
        // later. Restore it first, breaking ties by descending tool and server.
        ordered.sort_by_cached_key(|(_, server)| Reverse(scan.depth(host, server)));
    }
    ordered
}
