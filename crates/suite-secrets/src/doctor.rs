use super::{Finding, Health, Result, Secrets, inspect_private, shell_quote, transaction};

const PENDING_RECOVERY: &str = "secrets-recovery-pending";

impl Health {
    pub fn pending_recovery(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.code == PENDING_RECOVERY)
    }
}

impl Secrets {
    /// Modes, symlinks, index drift, expiry and unclassifiable files.
    pub fn doctor(&self) -> Result<Health> {
        self.diagnose(false)
    }

    /// Inspect without taking the secrets lock or replaying a transaction.
    pub fn doctor_read_only(&self) -> Result<Health> {
        self.diagnose(true)
    }

    fn diagnose(&self, read_only: bool) -> Result<Health> {
        let mut findings = Vec::new();
        // A refused root must never be traversed, including for leftovers.
        if let Err(finding) = inspect_private(&self.root, true, self.quarantine_parent())
            && finding.code != "missing"
        {
            return Ok(Health {
                entries: 0,
                recovered: false,
                findings: vec![finding],
            });
        }
        for name in ["store", "prev"] {
            if let Err(finding) =
                inspect_private(&self.root.join(name), true, self.quarantine_parent())
                && finding.code != "missing"
            {
                findings.push(finding);
            }
        }
        if read_only {
            if let Err(finding) = self.inspect_tree(&self.root.join(".lock")) {
                findings.push(finding);
            }
            if transaction::pending(self)? {
                let pending = self.root.join(transaction::PENDING);
                if let Err(finding) = self.inspect_tree_as(&pending, true) {
                    findings.push(finding);
                }
                // A partial publication can mix generations. Never open the
                // intent or diagnose that inventory as missing or unindexed.
                findings.push(Finding {
                    code: PENDING_RECOVERY,
                    subject: pending.display().to_string(),
                    detail:
                        "Secrets recovery pending. Skipped the secrets inventory in read-only mode."
                            .into(),
                    repair: "asuite secrets doctor".into(),
                });
            }
        } else if !findings.is_empty() {
            self.report_generation_leftovers(None, &mut findings)?;
            return Ok(Health {
                entries: 0,
                recovered: false,
                findings,
            });
        }
        let (lock, recovered) = if read_only {
            (None, false)
        } else {
            match self.read_lock_with_recovery() {
                Ok(lock) => lock,
                Err(error) if transaction::pending(self)? => {
                    let pending = self.root.join(transaction::PENDING);
                    findings.push(Finding {
                        code: "secrets-recovery",
                        subject: pending.display().to_string(),
                        detail: format!("cannot recover the pending secrets write: {error}"),
                        repair: format!(
                            "ls -ld -- {} {}  # restore the reported staging or permissions, then rerun asuite secrets doctor",
                            shell_quote(&pending),
                            shell_quote(&pending.join("intent.json"))
                        ),
                    });
                    self.report_generation_leftovers(None, &mut findings)?;
                    return Ok(Health {
                        entries: 0,
                        recovered: false,
                        findings,
                    });
                }
                Err(error) => return Err(error),
            }
        };
        for name in ["index.toml", "prev.toml"] {
            if let Err(finding) = self.inspect_tree(&self.root.join(name)) {
                findings.push(finding);
            }
        }
        let inventory_safe = findings.is_empty();
        let inventory = (|| -> Result<_> {
            // Only a locked scan can distinguish abandoned staging from a
            // live writer and safely suggest removing it.
            if !read_only {
                self.report_generation_leftovers(lock.as_ref(), &mut findings)?;
            }
            if !inventory_safe {
                return Ok(None);
            }
            Ok(Some((self.read_index("index.toml")?, self.walk_store()?)))
        })();
        let (index, walk) = match inventory {
            Ok(Some(inventory)) => inventory,
            Ok(None) => {
                return Ok(Health {
                    entries: 0,
                    recovered,
                    findings,
                });
            }
            Err(error) if recovered => {
                findings.push(Finding {
                    code: "secrets-unreadable",
                    subject: self.root.display().to_string(),
                    detail: error.to_string(),
                    repair: "asuite secrets doctor".into(),
                });
                return Ok(Health {
                    entries: 0,
                    recovered,
                    findings,
                });
            }
            Err(error) => return Err(error),
        };
        Ok(self.inventory_health(index, walk, findings, recovered))
    }
}
