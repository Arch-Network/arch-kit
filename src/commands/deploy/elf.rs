use arch_sdk::{
    AccountInfo, MAX_TX_BATCH_SIZE, Status,
    arch_program::{
        account::AccountMeta,
        bpf_loader::{BPF_LOADER_ID, LoaderState, LoaderStatus},
        compute_budget::ComputeBudgetInstruction,
        instruction::Instruction,
        loader_instruction as loader,
        pubkey::Pubkey,
        rent::minimum_rent,
        sanitized::ArchMessage,
        system_instruction,
    },
    blocking::ArchRpcClient,
    build_and_sign_transaction, extend_bytes_max_len, generate_new_keypair,
};
use bitcoin::{key::Keypair, secp256k1::Secp256k1};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::{
    error::{CliError, Result},
    transaction::send_with_keypairs,
};

const HEADER: usize = LoaderState::program_data_offset();

fn address(key: &Keypair) -> Pubkey {
    Pubkey::from_slice(&key.x_only_public_key().0.serialize())
}

fn verify_header(account: &AccountInfo, authority: Pubkey, executable: bool) -> Result<()> {
    let status = if executable {
        LoaderStatus::Deployed
    } else {
        LoaderStatus::Retracted
    };
    if account.owner != BPF_LOADER_ID
        || account.is_executable != executable
        || account.data.get(..32) != Some(authority.as_ref())
        || account.data.get(32..HEADER) != Some(&(status as u64).to_le_bytes())
    {
        return Err(CliError::ProgramDeploy(format!(
            "expected a {status:?} loader account controlled by {authority}"
        )));
    }
    Ok(())
}

pub(super) fn check_destination(
    existing: Option<&AccountInfo>,
    authority: Pubkey,
    elf: &[u8],
) -> Result<bool> {
    let Some(account) = existing else {
        return Ok(false);
    };
    if !account.is_executable && account.data.is_empty() {
        return Ok(false);
    }
    verify_header(account, authority, account.is_executable)?;
    Ok(account.is_executable && account.data[HEADER..] == *elf)
}

// The validator clears the source data on Deploy but keeps its rent. Derive
// reusable buffer addresses without needing another long-lived key file.
fn buffer_key(authority: &Keypair, program: Pubkey, slot: u8) -> Result<Keypair> {
    let mut secret = [0; 32];
    Hkdf::<Sha256>::new(Some(program.as_ref()), &authority.secret_bytes())
        .expand_multi_info(&[b"arch-kit/upgrade-buffer/v1", &[slot]], &mut secret)
        .map_err(|_| CliError::ProgramDeploy("buffer key derivation failed".into()))?;
    Keypair::from_seckey_slice(&Secp256k1::new(), &secret)
        .map_err(|_| CliError::ProgramDeploy("invalid buffer key".into()))
}

fn upgrade_buffer(
    client: &ArchRpcClient,
    program: Pubkey,
    authority: &Keypair,
) -> Result<(Keypair, Option<AccountInfo>)> {
    // Retry interrupted writes under our authority, but skip sealed buffers.
    // Bound the number of RPC reads if earlier processes died while sealed.
    for slot in 0..16 {
        let key = buffer_key(authority, program, slot)?;
        match client.read_account_info(address(&key)) {
            Err(arch_sdk::ArchError::NotFound(_)) => return Ok((key, None)),
            Err(error) => return Err(error.into()),
            Ok(account)
                if account.owner == BPF_LOADER_ID
                    && !account.is_executable
                    && (account.data.is_empty()
                        || verify_header(&account, address(authority), false).is_ok()) =>
            {
                return Ok((key, Some(account)));
            }
            Ok(_) => continue,
        }
    }
    Err(CliError::ProgramDeploy("no free upgrade buffer".into()))
}

pub(super) fn deploy(
    client: &ArchRpcClient,
    program_key: Keypair,
    authority_key: Keypair,
    existing: Option<&AccountInfo>,
    elf: &[u8],
) -> Result<()> {
    let program = address(&program_key);
    let authority = address(&authority_key);
    if let Some(live) = existing.filter(|a| a.is_executable) {
        let (buffer_key, prior) = upgrade_buffer(client, program, &authority_key)?;
        println!("  Upgrade buffer: {}", address(&buffer_key));
        stage(client, buffer_key, authority_key, prior.as_ref(), elf)?;
        replace(client, program, authority_key, buffer_key, live, elf)?;
    } else {
        stage(client, program_key, authority_key, existing, elf)?;
        verify_elf(client, program, authority, false, elf)?;
        send_with_keypairs(
            client,
            "activate program",
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(u32::MAX),
                loader::deploy(program, authority),
            ],
            authority,
            vec![authority_key],
        )?;
    }
    verify_elf(client, program, authority, true, elf)
}

fn stage(
    client: &ArchRpcClient,
    target_key: Keypair,
    authority_key: Keypair,
    prior: Option<&AccountInfo>,
    elf: &[u8],
) -> Result<()> {
    let authority = address(&authority_key);
    let target = address(&target_key);
    let rent = minimum_rent(HEADER + elf.len());
    let mut setup = Vec::new();
    match prior {
        None => setup.push(system_instruction::create_account(
            &authority,
            &target,
            rent,
            0,
            &BPF_LOADER_ID,
        )),
        Some(account) if account.lamports < rent => setup.push(system_instruction::transfer(
            &authority,
            &target,
            rent - account.lamports,
        )),
        _ => {}
    }
    if prior.is_none_or(|a| a.data.len() != HEADER + elf.len()) {
        setup.push(loader::truncate(target, authority, elf.len() as u32));
    }
    if !setup.is_empty() {
        send_with_keypairs(
            client,
            "prepare ELF upload",
            setup,
            authority,
            vec![authority_key, target_key],
        )?;
    }

    upload(client, target, authority_key, elf)
}

fn replace(
    client: &ArchRpcClient,
    program: Pubkey,
    authority_key: Keypair,
    target_key: Keypair,
    live: &AccountInfo,
    elf: &[u8],
) -> Result<()> {
    let target = address(&target_key);
    let authority = address(&authority_key);
    let rent = minimum_rent(HEADER + elf.len());
    // A concurrent uploader can race the initial read of an empty buffer.
    // Seal it before verifying bytes. Only this attempt can unseal it,
    // and the transfer back and replacement commit in one transaction.
    let (lock_key, lock, _) = generate_new_keypair(client.config.network);
    let signers = vec![authority_key, target_key, lock_key];
    send_with_keypairs(
        client,
        "seal upgrade buffer",
        vec![loader::transfer_authority(target, authority, lock)],
        authority,
        signers.clone(),
    )?;
    let result = verify_elf(client, target, lock, false, elf).and_then(|()| {
        // Do not knowingly replace a different release after a long upload.
        let current = client.read_account_info(program)?;
        if !current.is_executable || current.owner != BPF_LOADER_ID || current.data != live.data {
            return Err(CliError::ProgramDeploy(
                "program changed during upload".into(),
            ));
        }
        let instructions = replacement(
            program,
            authority,
            target,
            lock,
            rent.saturating_sub(current.lamports),
        );
        send_with_keypairs(
            client,
            "activate program",
            instructions,
            authority,
            signers.clone(),
        )
    });
    if let Err(error) = result {
        // This can only clear our own sealed buffer, even if activation
        // actually landed and the RPC reply was lost.
        if let Err(cleanup) = send_with_keypairs(
            client,
            "clear upgrade buffer",
            vec![loader::truncate(target, lock, 0)],
            authority,
            signers,
        ) {
            eprintln!("Could not clear buffer {target}: {cleanup}");
        }
        return Err(error);
    }
    Ok(())
}

fn replacement(
    program: Pubkey,
    authority: Pubkey,
    buffer: Pubkey,
    lock: Pubkey,
    growth: u64,
) -> Vec<Instruction> {
    let mut instructions = vec![
        ComputeBudgetInstruction::set_compute_unit_limit(u32::MAX),
        loader::transfer_authority(buffer, lock, authority),
        loader::retract(program, authority),
    ];
    if growth > 0 {
        instructions.push(system_instruction::transfer(&authority, &program, growth));
    }
    // SDK 0.12 only exposes the two-account form of Deploy.
    let mut deploy = loader::deploy(program, authority);
    deploy.accounts.push(AccountMeta::new(buffer, false));
    instructions.push(deploy);
    instructions
}

fn verify_elf(
    client: &ArchRpcClient,
    program: Pubkey,
    authority: Pubkey,
    executable: bool,
    elf: &[u8],
) -> Result<()> {
    let account = client.read_account_info(program)?;
    verify_header(&account, authority, executable)?;
    if account.data[HEADER..] != *elf {
        return Err(CliError::ProgramDeploy(format!(
            "ELF mismatch at {program}"
        )));
    }
    Ok(())
}

fn upload(client: &ArchRpcClient, target: Pubkey, key: Keypair, elf: &[u8]) -> Result<()> {
    let authority = address(&key);
    let chunk_size = extend_bytes_max_len();
    let batch_size = chunk_size * MAX_TX_BATCH_SIZE;
    for (batch, bytes) in elf.chunks(batch_size).enumerate() {
        let hash = client.get_best_finalized_block_hash()?;
        let mut transactions = Vec::new();
        for (index, chunk) in bytes.chunks(chunk_size).enumerate() {
            let offset = batch * batch_size + index * chunk_size;
            let write = loader::write(target, authority, offset as u32, chunk.to_vec());
            let message = ArchMessage::new(&[write], Some(authority), hash);
            transactions.push(build_and_sign_transaction(
                message,
                vec![key],
                client.config.network,
            )?);
        }
        println!(
            "Sending ELF batch {}/{} ({} transactions)",
            batch + 1,
            elf.len().div_ceil(batch_size),
            transactions.len()
        );
        let ids = client.send_transactions(transactions)?;
        if ids.len() != bytes.len().div_ceil(chunk_size) {
            return Err(CliError::ProgramDeploy(
                "incomplete ELF batch response".into(),
            ));
        }
        for id in ids {
            let processed = client.wait_for_processed_transaction(&id)?;
            if processed.status != Status::Processed {
                return Err(CliError::TransactionFailed {
                    action: format!("ELF write ({id})"),
                    status: format!("{:?}", processed.status),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_keeps_the_program_writable_and_only_funds_growth() {
        let [program, authority, buffer, lock] = [1, 2, 3, 4].map(|b| Pubkey::from([b; 32]));
        for growth in [0, 50_000] {
            let instructions = replacement(program, authority, buffer, lock, growth);
            let deploy = instructions.last().unwrap();
            assert!(loader::is_deploy_instruction(&deploy.data));
            assert_eq!(deploy.accounts[0], AccountMeta::new(program, false));
            assert_eq!(deploy.accounts[2], AccountMeta::new(buffer, false));
            let transfers: Vec<_> = instructions
                .iter()
                .filter(|ix| ix.program_id == Pubkey::system_program())
                .collect();
            if growth == 0 {
                assert!(transfers.is_empty());
            } else {
                assert_eq!(
                    transfers,
                    [&system_instruction::transfer(&authority, &program, growth)]
                );
            }
            let message = ArchMessage::new(
                &instructions,
                Some(authority),
                arch_sdk::arch_program::hash::Hash::from([0; 32]),
            );
            let required = &message.account_keys[..message.header.num_required_signatures as usize];
            assert_eq!(required.len(), 3);
            assert!(
                required.contains(&authority)
                    && required.contains(&lock)
                    && required.contains(&buffer)
            );
        }
    }
}
