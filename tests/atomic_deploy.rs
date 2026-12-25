//! Run against a disposable local validator with a faucet and two different SBF binaries.
use arch_sdk::{
    Config,
    arch_program::{
        bpf_loader::{BPF_LOADER_ID, LoaderState},
        loader_instruction as loader,
    },
    blocking::ArchRpcClient,
    generate_new_keypair,
};
use std::{fs, path::Path, process::Command, thread, time::Duration};

const RPC: &str = "http://127.0.0.1:9102";

#[test]
#[ignore = "requires regtest on port 9102 and ARCH_KIT_OLD_ELF / ARCH_KIT_NEW_ELF"]
fn atomic_deploy() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        arch_node_url: RPC.into(),
        ..Config::localnet()
    };
    let client = ArchRpcClient::new(&config);
    let (key, program, _) = generate_new_keypair(config.network);
    let program_file = dir.path().join("program.key");
    fs::write(&program_file, hex::encode(key.secret_bytes())).unwrap();
    let old = std::env::var("ARCH_KIT_OLD_ELF").unwrap();
    let new = std::env::var("ARCH_KIT_NEW_ELF").unwrap();
    let invalid = dir.path().join("invalid.so");
    fs::write(&invalid, b"invalid ELF for rollback test").unwrap();
    let old_bytes = fs::read(&old).unwrap();
    let new_bytes = fs::read(&new).unwrap();
    assert!(old_bytes != new_bytes);

    let deploy = |elf: &Path| {
        Command::new(env!("CARGO_BIN_EXE_arch-kit"))
            .args([
                "--rpc-url",
                RPC,
                "--bitcoin-network",
                "regtest",
                "deploy",
                "--fund-authority",
                "--generate-if-missing",
                "--program-key",
            ])
            .arg(&program_file)
            .arg("--authority")
            .arg(dir.path().join("authority.key"))
            .arg("--expect-program-id")
            .arg(program.to_string())
            .arg("--elf")
            .arg(elf)
            .output()
            .unwrap()
    };
    let read = || {
        let account = client.read_account_info(program).unwrap();
        assert!(account.is_executable);
        account.data[LoaderState::program_data_offset()..].to_vec()
    };
    let first = deploy(Path::new(&old));
    assert!(first.status.success(), "{first:?}");
    assert!(read() == old_bytes);
    let rejected = deploy(&invalid);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("activate program transaction finished with status Failed"),
        "{rejected:?}"
    );
    assert!(read() == old_bytes);

    let result = thread::scope(|scope| {
        let upgrade = scope.spawn(|| deploy(Path::new(&new)));
        let mut samples = 0;
        while !upgrade.is_finished() {
            let bytes = read();
            assert!(bytes == old_bytes || bytes == new_bytes);
            samples += 1;
            thread::sleep(Duration::from_millis(50));
        }
        let result = upgrade.join().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(samples > 0);
        println!("{samples} reads during upgrade, all executable and complete");
        result
    });
    assert!(read() == new_bytes);

    // Polling alone could miss a short outage. Inspect the committed transaction too.
    let output = String::from_utf8(result.stdout).unwrap();
    let field = |prefix: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
            .unwrap()
    };
    let id = field("activate program: ").parse().unwrap();
    let message = client
        .get_processed_transaction(&id)
        .unwrap()
        .unwrap()
        .runtime_transaction
        .message;
    let mut actions = message.instructions.iter().filter(|ix| {
        message.account_keys[ix.program_id_index as usize] == BPF_LOADER_ID
            && message.account_keys[ix.accounts[0] as usize] == program
    });
    assert!(loader::is_retract_instruction(
        &actions.next().unwrap().data
    ));
    let activation = actions.next().unwrap();
    assert!(loader::is_deploy_instruction(&activation.data));
    let buffer = message.account_keys[activation.accounts[2] as usize];
    assert_eq!(buffer.to_string(), field("Upgrade buffer: "));
    assert!(actions.next().is_none());
    assert!(client.read_account_info(buffer).unwrap().data.is_empty());

    let noop = deploy(Path::new(&new));
    assert!(noop.status.success());
    assert!(String::from_utf8_lossy(&noop.stdout).contains("skipping ELF upload"));
    let shrink = deploy(Path::new(&old));
    assert!(shrink.status.success(), "{shrink:?}");
    assert!(String::from_utf8_lossy(&shrink.stdout).contains(&format!("Upgrade buffer: {buffer}")));
    assert!(read() == old_bytes);
}
