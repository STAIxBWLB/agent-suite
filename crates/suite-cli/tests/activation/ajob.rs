use super::binary_release::BinaryRelease;

const AJOB: BinaryRelease = BinaryRelease {
    id: "ajob",
    source: "STAIxBWLB/agent-jobs",
};

#[test]
fn ajob_bundled_preview() {
    AJOB.bundled_preview();
}

#[test]
fn ajob_binary_only_lifecycle() {
    AJOB.binary_only_lifecycle();
}

#[test]
fn ajob_archive_refusals() {
    AJOB.archive_refusals();
}

#[test]
fn ajob_foreign_link() {
    AJOB.foreign_link();
}

#[test]
fn ajob_regular_file_is_not_adoptable() {
    AJOB.regular_file_is_not_adoptable();
}
