use daepilot_client::protocol::{Choice, TaskRun};
use daepilot_client::testing::TestDaemon;
use serde_json::json;

#[test]
fn the_user_allows_a_change() {
    let daemon = TestDaemon::start("allows");
    daemon.agent(|turn| {
        turn.say("Let me see. ");
        let yes = turn.wants(
            "Write",
            json!({ "file_path": "README.md", "content": "# Hello" }),
        );
        Ok(if yes { "Written." } else { "Not written." })
    });
    let daepilot = daemon.client("my-app");
    let task = daepilot
        .run(TaskRun {
            folder: Some(daemon.folder.to_string_lossy().into()),
            ..TaskRun::new("Write a README.")
        })
        .unwrap();
    let (waits, prompts) = std::sync::mpsc::channel();
    daepilot.on_waiting(move |all| all.iter().for_each(|p| drop(waits.send(p.id.clone()))));
    daepilot
        .answer(&prompts.recv().unwrap(), Choice::Allow)
        .unwrap();
    assert_eq!(task.result().unwrap(), "Written.");
}
