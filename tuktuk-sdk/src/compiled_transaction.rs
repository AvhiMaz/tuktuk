use std::{collections::HashSet, result::Result, str::FromStr};

use anchor_lang::prelude::AccountMeta as AnchorAccountMeta;
use anchor_lang::prelude::Pubkey as AnchorPubkey;
use anchor_lang::{InstructionData, ToAccountMetas};
use base64::{prelude::BASE64_STANDARD, Engine};
use bytemuck::{bytes_of, Pod, Zeroable};
use serde::Deserialize;
use solana_client::client_error::reqwest;
use solana_ed25519_program::{DATA_START, PUBKEY_SERIALIZED_SIZE, SIGNATURE_SERIALIZED_SIZE};
use solana_sdk::message::AddressLookupTableAccount;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
};
use tuktuk_program::{tuktuk, TaskQueueV0, TaskV0, TransactionSourceV0};

// ed25519 program ID: Ed25519SigVerify111111111111111111111111111
const ED25519_PROGRAM_ID_ANCHOR: AnchorPubkey =
    anchor_lang::pubkey!("Ed25519SigVerify111111111111111111111111111");

fn from_anchor(pk: AnchorPubkey) -> Pubkey {
    Pubkey::new_from_array(pk.to_bytes())
}

fn anchor_meta_to_sdk(m: AnchorAccountMeta) -> AccountMeta {
    AccountMeta {
        pubkey: from_anchor(m.pubkey),
        is_signer: m.is_signer,
        is_writable: m.is_writable,
    }
}

use crate::{
    client::{GetAnchorAccount, LookupTableResolver},
    error::Error,
};

pub fn next_available_task_ids_excluding_in_progress(
    capacity: u16,
    task_bitmap: &[u8],
    n: u8,
    in_progress_task_ids: &HashSet<u16>,
    start_idx: usize,
) -> Result<Vec<u16>, Error> {
    if n == 0 {
        return Ok(vec![]);
    }

    let mut available_task_ids = Vec::new();
    for offset in 0..task_bitmap.len() {
        let byte_idx = (start_idx + offset) % task_bitmap.len();
        let byte = task_bitmap[byte_idx];
        if byte != 0xff {
            // If byte is not all 1s
            for bit_idx in 0..8 {
                let id = (byte_idx * 8 + bit_idx) as u16;
                if id < capacity
                    && byte & (1 << bit_idx) == 0
                    && !in_progress_task_ids.contains(&id)
                {
                    available_task_ids.push(id);
                    if available_task_ids.len() == n as usize {
                        return Ok(available_task_ids);
                    }
                }
            }
        }
    }

    // Return error if we couldn't find enough free task IDs
    if available_task_ids.len() < n as usize && n > 0 {
        Err(Error::NotEnoughFreeTasks)
    } else {
        Ok(available_task_ids)
    }
}

#[derive(Debug, Clone)]
pub struct RunTaskResult {
    pub instructions: Vec<Instruction>,
    pub free_task_ids: Vec<u16>,
    pub lookup_tables: Vec<AddressLookupTableAccount>,
}

pub async fn run_ix_with_free_tasks(
    task_key: Pubkey,
    task: &TaskV0,
    payer: Pubkey,
    next_available: Vec<u16>,
    lookup_table_pubkeys: Vec<Pubkey>,
    lut_resolver: &impl LookupTableResolver,
) -> Result<RunTaskResult, Error> {
    let transaction = &task.transaction;

    let free_tasks = next_available
        .iter()
        .map(|id| AccountMeta {
            pubkey: from_anchor(
                AnchorPubkey::find_program_address(
                    &[b"task", task.task_queue.as_ref(), &id.to_le_bytes()],
                    &tuktuk_program::tuktuk::ID,
                )
                .0,
            ),
            is_signer: false,
            is_writable: true,
        })
        .collect::<Vec<_>>();

    let task_queue_v3 = from_anchor(task.task_queue);
    let task_key_anchor = AnchorPubkey::new_from_array(task_key.to_bytes());
    let payer_anchor = AnchorPubkey::new_from_array(payer.to_bytes());

    match transaction {
        TransactionSourceV0::CompiledV0(transaction) => {
            let remaining_accounts: Vec<AccountMeta> = transaction
                .accounts
                .iter()
                .enumerate()
                .map(|(index, acc)| {
                    let is_writable = index < transaction.num_rw_signers as usize
                        || (index
                            >= (transaction.num_rw_signers + transaction.num_ro_signers) as usize
                            && index
                                < (transaction.num_rw_signers
                                    + transaction.num_ro_signers
                                    + transaction.num_rw)
                                    as usize);

                    AccountMeta {
                        pubkey: from_anchor(*acc),
                        is_signer: false,
                        is_writable,
                    }
                })
                .collect();

            let ix_accounts = tuktuk_program::client::accounts::RunTaskV0 {
                rent_refund: task.rent_refund,
                task_queue: task.task_queue,
                task: task_key_anchor,
                crank_turner: payer_anchor,
                system_program: anchor_lang::system_program::ID,
                sysvar_instructions: anchor_lang::solana_program::sysvar::instructions::ID,
            };

            let all_accounts: Vec<AccountMeta> = ix_accounts
                .to_account_metas(None)
                .into_iter()
                .map(anchor_meta_to_sdk)
                .chain(remaining_accounts)
                .chain(free_tasks)
                .collect();

            let lookup_tables = lut_resolver
                .resolve_lookup_tables(lookup_table_pubkeys)
                .await?;

            Ok(RunTaskResult {
                instructions: vec![Instruction {
                    program_id: from_anchor(tuktuk_program::tuktuk::ID),
                    accounts: all_accounts,
                    data: tuktuk::client::args::RunTaskV0 {
                        args: tuktuk_program::types::RunTaskArgsV0 {
                            free_task_ids: next_available.clone(),
                        },
                    }
                    .data(),
                }],
                lookup_tables,
                free_task_ids: next_available,
            })
        }
        TransactionSourceV0::RemoteV0 { signer, url } => {
            // Fetch the remote transaction
            let remote_transaction =
                fetch_remote_transaction(&task_queue_v3, &task_key, &task.queued_at, url).await?;
            let message = remote_transaction.transaction;
            let signature = remote_transaction.signature;
            let mut instruction_data = Vec::with_capacity(
                DATA_START
                    .saturating_add(SIGNATURE_SERIALIZED_SIZE)
                    .saturating_add(PUBKEY_SERIALIZED_SIZE)
                    .saturating_add(message.len()),
            );

            let num_signatures: u8 = 1;
            let public_key_offset = DATA_START;
            let signature_offset = public_key_offset.saturating_add(PUBKEY_SERIALIZED_SIZE);
            let message_data_offset = signature_offset.saturating_add(SIGNATURE_SERIALIZED_SIZE);

            // add padding byte so that offset structure is aligned
            instruction_data.extend_from_slice(bytes_of(&[num_signatures, 0]));

            let offsets = Ed25519SignatureOffsets {
                signature_offset: signature_offset as u16,
                signature_instruction_index: u16::MAX,
                public_key_offset: public_key_offset as u16,
                public_key_instruction_index: u16::MAX,
                message_data_offset: message_data_offset as u16,
                message_data_size: message.len() as u16,
                message_instruction_index: u16::MAX,
            };

            instruction_data.extend_from_slice(bytes_of(&offsets));
            instruction_data.extend_from_slice(signer.to_bytes().as_ref());
            instruction_data.extend_from_slice(&signature);
            instruction_data.extend_from_slice(&message);

            // Combine lookup table pubkeys from task queue and remote transaction
            let all_lut_pubkeys = [lookup_table_pubkeys, remote_transaction.lookup_tables].concat();
            let lookup_tables = lut_resolver.resolve_lookup_tables(all_lut_pubkeys).await?;

            let run_task_accounts: Vec<AccountMeta> = tuktuk::client::accounts::RunTaskV0 {
                rent_refund: task.rent_refund,
                task_queue: task.task_queue,
                task: task_key_anchor,
                crank_turner: payer_anchor,
                system_program: anchor_lang::system_program::ID,
                sysvar_instructions: anchor_lang::solana_program::sysvar::instructions::ID,
            }
            .to_account_metas(None)
            .into_iter()
            .map(anchor_meta_to_sdk)
            .chain(remote_transaction.remaining_accounts)
            .chain(free_tasks)
            .collect();

            Ok(RunTaskResult {
                lookup_tables,
                instructions: vec![
                    Instruction {
                        program_id: from_anchor(ED25519_PROGRAM_ID_ANCHOR),
                        accounts: vec![],
                        data: instruction_data,
                    },
                    Instruction {
                        program_id: from_anchor(tuktuk_program::tuktuk::ID),
                        accounts: run_task_accounts,
                        data: tuktuk::client::args::RunTaskV0 {
                            args: tuktuk_program::types::RunTaskArgsV0 {
                                free_task_ids: next_available.clone(),
                            },
                        }
                        .data(),
                    },
                ],
                free_task_ids: next_available,
            })
        }
    }
}

pub async fn run_ix(
    client: &impl GetAnchorAccount,
    lut_resolver: &impl LookupTableResolver,
    task_key: Pubkey,
    payer: Pubkey,
    in_progress_task_ids: &HashSet<u16>,
) -> Result<RunTaskResult, Error> {
    let task: TaskV0 = client
        .anchor_account(&task_key)
        .await?
        .ok_or_else(|| Error::AccountNotFound)?;

    let task_queue_key = from_anchor(task.task_queue);
    let task_queue: TaskQueueV0 = client
        .anchor_account(&task_queue_key)
        .await?
        .ok_or_else(|| Error::AccountNotFound)?;

    // Get next available task IDs excluding in-progress ones
    let next_available = next_available_task_ids_excluding_in_progress(
        task_queue.capacity,
        &task_queue.task_bitmap,
        task.free_tasks,
        in_progress_task_ids,
        rand::random_range(0..task_queue.task_bitmap.len()),
    )?;

    let lookup_table_pubkeys: Vec<Pubkey> = task_queue
        .lookup_tables
        .iter()
        .map(|p| from_anchor(*p))
        .collect();
    run_ix_with_free_tasks(
        task_key,
        &task,
        payer,
        next_available,
        lookup_table_pubkeys,
        lut_resolver,
    )
    .await
}

#[derive(Default, Debug, Copy, Clone, Zeroable, Pod, Eq, PartialEq)]
#[repr(C)]
pub struct Ed25519SignatureOffsets {
    signature_offset: u16,             // offset to ed25519 signature of 64 bytes
    signature_instruction_index: u16,  // instruction index to find signature
    public_key_offset: u16,            // offset to public key of 32 bytes
    public_key_instruction_index: u16, // instruction index to find public key
    message_data_offset: u16,          // offset to start of message data
    message_data_size: u16,            // size of message data
    message_instruction_index: u16,    // index of instruction data to get message data
}

#[derive(Deserialize)]
struct RemoteAccountMeta {
    pubkey: String,
    is_writable: bool,
    is_signer: bool,
}

#[derive(Deserialize)]
struct RemoteResponse {
    transaction: String,
    remaining_accounts: Vec<RemoteAccountMeta>,
    signature: String,
    lookup_tables: Option<Vec<String>>,
}

struct FetchedRemoteResponse {
    transaction: Vec<u8>,
    remaining_accounts: Vec<AccountMeta>,
    signature: Vec<u8>,
    lookup_tables: Vec<Pubkey>,
}

async fn fetch_remote_transaction(
    task_queue: &Pubkey,
    task: &Pubkey,
    task_queued_at: &i64,
    url: &str,
) -> Result<FetchedRemoteResponse, Error> {
    let client = reqwest::Client::new();
    let response = client
        .post(url)
        .json(&serde_json::json!({
            "task": task.to_string(),
            "task_queue": task_queue.to_string(),
            "task_queued_at": task_queued_at.to_string()
        }))
        .send()
        .await?;

    let json: RemoteResponse = response.json().await?;

    let remaining_accounts = json
        .remaining_accounts
        .into_iter()
        .map(|acc| {
            Ok(AccountMeta {
                pubkey: Pubkey::from_str(&acc.pubkey).map_err(Error::from)?,
                is_writable: acc.is_writable,
                is_signer: acc.is_signer,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let transaction_bytes = BASE64_STANDARD
        .decode(&json.transaction)
        .map_err(Error::from)?;
    let signature_bytes = BASE64_STANDARD
        .decode(&json.signature)
        .map_err(Error::from)?;

    let lookup_tables = json
        .lookup_tables
        .unwrap_or_default()
        .into_iter()
        .map(|key| Pubkey::from_str(&key).map_err(Error::from))
        .collect::<Result<Vec<_>, Error>>()?;

    Ok(FetchedRemoteResponse {
        transaction: transaction_bytes,
        remaining_accounts,
        signature: signature_bytes,
        lookup_tables,
    })
}
