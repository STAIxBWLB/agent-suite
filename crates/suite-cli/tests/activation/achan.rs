use super::binary_release::BinaryRelease;

const ACHAN: BinaryRelease = BinaryRelease {
    id: "achan",
    source: "STAIxBWLB/agent-channels",
};

#[test]
fn achan_bundled_preview() {
    ACHAN.bundled_preview();
}

#[test]
fn achan_binary_only_lifecycle() {
    ACHAN.binary_only_lifecycle();
}

#[test]
fn achan_archive_refusals() {
    ACHAN.archive_refusals();
}

#[test]
fn achan_foreign_link() {
    ACHAN.foreign_link();
}

#[test]
fn achan_regular_file_is_not_adoptable() {
    ACHAN.regular_file_is_not_adoptable();
}
