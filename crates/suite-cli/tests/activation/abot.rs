use super::binary_release::BinaryRelease;

const ABOT: BinaryRelease = BinaryRelease {
    id: "abot",
    source: "STAIxBWLB/agent-bots",
};

#[test]
fn abot_bundled_preview() {
    ABOT.bundled_preview();
}

#[test]
fn abot_binary_only_lifecycle() {
    ABOT.binary_only_lifecycle();
}

#[test]
fn abot_archive_refusals() {
    ABOT.archive_refusals();
}

#[test]
fn abot_foreign_link() {
    ABOT.foreign_link();
}

#[test]
fn abot_regular_file_is_not_adoptable() {
    ABOT.regular_file_is_not_adoptable();
}
