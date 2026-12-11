//! Regression tests for the mint/destination validation fix.
//!
//! Before the fix: (1) Create recorded `mint_address` in the header but never
//! enforced it, so a contract could claim to vest mint A while locking and
//! paying out mint B; (2) the destination was never validated, so a garbage
//! pubkey or the vesting token account itself as destination permanently
//! bricked the locked funds (Unlock fails or consumes the schedule via
//! self-transfer, and ChangeDestination cannot repair either case).
//!
//! These tests assert both attacks are now rejected at Create /
//! ChangeDestination time and that the normal create -> change-destination
//! -> unlock flow still works.

use solana_program::program_pack::Pack;
use solana_program_test::{processor, ProgramTest, ProgramTestContext};
use solana_sdk::{
    instruction::Instruction,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    system_instruction,
    transaction::Transaction,
};
use spl_token::state::{Account as TokenAccount, Mint};
use token_vesting::instruction::{change_destination, create, init, unlock, Schedule};

async fn setup() -> (ProgramTestContext, Pubkey) {
    let vesting_id = Pubkey::new_unique();
    let mut pt = ProgramTest::default();
    pt.add_program(
        "token_vesting",
        vesting_id,
        processor!(token_vesting::processor::Processor::process_instruction),
    );
    pt.add_program(
        "spl_token",
        spl_token::id(),
        processor!(spl_token::processor::Processor::process),
    );
    (pt.start_with_context().await, vesting_id)
}

async fn send(ctx: &mut ProgramTestContext, ixs: &[Instruction], signers: &[&Keypair]) {
    let payer = ctx.payer.insecure_clone();
    let bh = ctx.banks_client.get_latest_blockhash().await.unwrap();
    let mut all: Vec<&Keypair> = vec![&payer];
    all.extend_from_slice(signers);
    let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, bh);
    ctx.banks_client.process_transaction(tx).await.unwrap();
}

async fn send_expect_err(
    ctx: &mut ProgramTestContext,
    ixs: &[Instruction],
    signers: &[&Keypair],
) -> String {
    let payer = ctx.payer.insecure_clone();
    let bh = ctx.banks_client.get_latest_blockhash().await.unwrap();
    let mut all: Vec<&Keypair> = vec![&payer];
    all.extend_from_slice(signers);
    let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, bh);
    match ctx.banks_client.process_transaction(tx).await {
        Ok(()) => panic!("expected transaction to fail, but it succeeded"),
        Err(e) => format!("{:?}", e),
    }
}

async fn make_mint(ctx: &mut ProgramTestContext, authority: &Keypair) -> Keypair {
    let mint = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let payer = ctx.payer.pubkey();
    send(
        ctx,
        &[
            system_instruction::create_account(
                &payer,
                &mint.pubkey(),
                rent.minimum_balance(Mint::LEN),
                Mint::LEN as u64,
                &spl_token::id(),
            ),
            spl_token::instruction::initialize_mint2(
                &spl_token::id(),
                &mint.pubkey(),
                &authority.pubkey(),
                None,
                0,
            )
            .unwrap(),
        ],
        &[&mint],
    )
    .await;
    mint
}

async fn make_token_account(
    ctx: &mut ProgramTestContext,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Keypair {
    let acct = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let payer = ctx.payer.pubkey();
    send(
        ctx,
        &[
            system_instruction::create_account(
                &payer,
                &acct.pubkey(),
                rent.minimum_balance(TokenAccount::LEN),
                TokenAccount::LEN as u64,
                &spl_token::id(),
            ),
            spl_token::instruction::initialize_account3(
                &spl_token::id(),
                &acct.pubkey(),
                mint,
                owner,
            )
            .unwrap(),
        ],
        &[&acct],
    )
    .await;
    acct
}

async fn mint_to(
    ctx: &mut ProgramTestContext,
    mint: &Pubkey,
    dest: &Pubkey,
    authority: &Keypair,
    amount: u64,
) {
    send(
        ctx,
        &[spl_token::instruction::mint_to(
            &spl_token::id(),
            mint,
            dest,
            &authority.pubkey(),
            &[],
            amount,
        )
        .unwrap()],
        &[authority],
    )
    .await;
}

async fn token_amount(ctx: &mut ProgramTestContext, key: &Pubkey) -> u64 {
    let acct = ctx
        .banks_client
        .get_account(*key)
        .await
        .unwrap()
        .expect("token account exists");
    TokenAccount::unpack(&acct.data).unwrap().amount
}

fn pda(vesting_id: &Pubkey, seeds: [u8; 32]) -> Pubkey {
    Pubkey::create_program_address(&[&seeds], vesting_id).unwrap()
}

fn find_seeds(vesting_id: &Pubkey, start: u8) -> [u8; 32] {
    let mut n = start;
    loop {
        let seeds = [n; 32];
        if Pubkey::create_program_address(&[&seeds], vesting_id).is_ok() {
            return seeds;
        }
        n = n.wrapping_add(1);
    }
}

async fn init_vesting(
    ctx: &mut ProgramTestContext,
    vesting_id: &Pubkey,
    seeds: [u8; 32],
    num_schedules: u32,
) {
    let payer = ctx.payer.pubkey();
    send(
        ctx,
        &[init(
            &solana_sdk::system_program::id(),
            &solana_sdk::sysvar::rent::id(),
            vesting_id,
            &payer,
            &pda(vesting_id, seeds),
            seeds,
            num_schedules,
        )
        .unwrap()],
        &[],
    )
    .await;
}

struct Fixture {
    seeds: [u8; 32],
    vesting_acct: Pubkey,
    vesting_token: Keypair,
    source: Keypair,
}

/// Init a vesting account plus vesting/source token accounts of `mint`,
/// with the source funded with 500.
async fn fixture(
    ctx: &mut ProgramTestContext,
    vesting_id: &Pubkey,
    seed_start: u8,
    mint: &Pubkey,
    mint_auth: &Keypair,
    funder: &Keypair,
) -> Fixture {
    let seeds = find_seeds(vesting_id, seed_start);
    let vesting_acct = pda(vesting_id, seeds);
    init_vesting(ctx, vesting_id, seeds, 1).await;
    let vesting_token = make_token_account(ctx, mint, &vesting_acct).await;
    let source = make_token_account(ctx, mint, &funder.pubkey()).await;
    mint_to(ctx, mint, &source.pubkey(), mint_auth, 500).await;
    Fixture {
        seeds,
        vesting_acct,
        vesting_token,
        source,
    }
}

fn create_ix(
    vesting_id: &Pubkey,
    f: &Fixture,
    funder: &Keypair,
    destination: &Pubkey,
    header_mint: &Pubkey,
) -> Instruction {
    create(
        vesting_id,
        &spl_token::id(),
        &f.vesting_acct,
        &f.vesting_token.pubkey(),
        &funder.pubkey(),
        &f.source.pubkey(),
        destination,
        header_mint,
        vec![Schedule {
            release_time: 0,
            amount: 500,
        }],
        f.seeds,
    )
    .unwrap()
}

#[tokio::test]
async fn normal_flow_still_works() {
    let (mut ctx, vesting_id) = setup().await;
    let funder = Keypair::new();
    let beneficiary = Keypair::new();
    let mint_auth = Keypair::new();
    let mint = make_mint(&mut ctx, &mint_auth).await;
    let f = fixture(&mut ctx, &vesting_id, 10, &mint.pubkey(), &mint_auth, &funder).await;
    let destination = make_token_account(&mut ctx, &mint.pubkey(), &beneficiary.pubkey()).await;
    let new_destination =
        make_token_account(&mut ctx, &mint.pubkey(), &beneficiary.pubkey()).await;

    send(
        &mut ctx,
        &[create_ix(
            &vesting_id,
            &f,
            &funder,
            &destination.pubkey(),
            &mint.pubkey(),
        )],
        &[&funder],
    )
    .await;
    assert_eq!(token_amount(&mut ctx, &f.vesting_token.pubkey()).await, 500);

    // ChangeDestination to another valid account of the same mint works.
    send(
        &mut ctx,
        &[change_destination(
            &vesting_id,
            &f.vesting_acct,
            &beneficiary.pubkey(),
            &destination.pubkey(),
            &new_destination.pubkey(),
            f.seeds,
        )
        .unwrap()],
        &[&beneficiary],
    )
    .await;

    send(
        &mut ctx,
        &[unlock(
            &vesting_id,
            &spl_token::id(),
            &solana_sdk::sysvar::clock::id(),
            &f.vesting_acct,
            &f.vesting_token.pubkey(),
            &new_destination.pubkey(),
            f.seeds,
        )
        .unwrap()],
        &[],
    )
    .await;
    assert_eq!(token_amount(&mut ctx, &new_destination.pubkey()).await, 500);
    assert_eq!(token_amount(&mut ctx, &f.vesting_token.pubkey()).await, 0);
    println!("REGRESSION normal flow: create + change_destination + unlock paid 500");
}

#[tokio::test]
async fn create_with_mismatched_header_mint_rejected() {
    let (mut ctx, vesting_id) = setup().await;
    let funder = Keypair::new();
    let beneficiary = Keypair::new();
    let mint_auth = Keypair::new();
    let mint_a = make_mint(&mut ctx, &mint_auth).await; // claimed in header
    let mint_b = make_mint(&mut ctx, &mint_auth).await; // actually locked
    let f = fixture(&mut ctx, &vesting_id, 40, &mint_b.pubkey(), &mint_auth, &funder).await;
    let destination =
        make_token_account(&mut ctx, &mint_b.pubkey(), &beneficiary.pubkey()).await;

    let err = send_expect_err(
        &mut ctx,
        &[create_ix(
            &vesting_id,
            &f,
            &funder,
            &destination.pubkey(),
            &mint_a.pubkey(),
        )],
        &[&funder],
    )
    .await;
    println!("REGRESSION mint mismatch Create rejected: {}", err);
    assert_eq!(token_amount(&mut ctx, &f.source.pubkey()).await, 500);
    assert_eq!(token_amount(&mut ctx, &f.vesting_token.pubkey()).await, 0);
    let header = ctx
        .banks_client
        .get_account(f.vesting_acct)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(header.data[64], 0, "contract must not be initialized");
}

#[tokio::test]
async fn create_with_bricking_destination_rejected() {
    let (mut ctx, vesting_id) = setup().await;
    let funder = Keypair::new();
    let beneficiary = Keypair::new();
    let mint_auth = Keypair::new();
    let mint = make_mint(&mut ctx, &mint_auth).await;
    let other_mint = make_mint(&mut ctx, &mint_auth).await;

    // (a) destination == vesting token account itself.
    let f = fixture(&mut ctx, &vesting_id, 70, &mint.pubkey(), &mint_auth, &funder).await;
    let err = send_expect_err(
        &mut ctx,
        &[create_ix(
            &vesting_id,
            &f,
            &funder,
            &f.vesting_token.pubkey(),
            &mint.pubkey(),
        )],
        &[&funder],
    )
    .await;
    println!("REGRESSION self-destination Create rejected: {}", err);
    assert_eq!(token_amount(&mut ctx, &f.source.pubkey()).await, 500);

    // (b) destination == garbage pubkey (not a token account).
    let f = fixture(&mut ctx, &vesting_id, 100, &mint.pubkey(), &mint_auth, &funder).await;
    let garbage = Pubkey::new_unique();
    let err = send_expect_err(
        &mut ctx,
        &[create_ix(&vesting_id, &f, &funder, &garbage, &mint.pubkey())],
        &[&funder],
    )
    .await;
    println!("REGRESSION garbage-destination Create rejected: {}", err);
    assert_eq!(token_amount(&mut ctx, &f.source.pubkey()).await, 500);

    // (c) destination is a token account of the wrong mint.
    let f = fixture(&mut ctx, &vesting_id, 130, &mint.pubkey(), &mint_auth, &funder).await;
    let wrong_mint_dest =
        make_token_account(&mut ctx, &other_mint.pubkey(), &beneficiary.pubkey()).await;
    let err = send_expect_err(
        &mut ctx,
        &[create_ix(
            &vesting_id,
            &f,
            &funder,
            &wrong_mint_dest.pubkey(),
            &mint.pubkey(),
        )],
        &[&funder],
    )
    .await;
    println!("REGRESSION wrong-mint-destination Create rejected: {}", err);
    assert_eq!(token_amount(&mut ctx, &f.source.pubkey()).await, 500);
}

#[tokio::test]
async fn change_destination_to_bricking_account_rejected() {
    let (mut ctx, vesting_id) = setup().await;
    let funder = Keypair::new();
    let beneficiary = Keypair::new();
    let mint_auth = Keypair::new();
    let mint = make_mint(&mut ctx, &mint_auth).await;
    let other_mint = make_mint(&mut ctx, &mint_auth).await;
    let f = fixture(&mut ctx, &vesting_id, 160, &mint.pubkey(), &mint_auth, &funder).await;
    let destination = make_token_account(&mut ctx, &mint.pubkey(), &beneficiary.pubkey()).await;
    send(
        &mut ctx,
        &[create_ix(
            &vesting_id,
            &f,
            &funder,
            &destination.pubkey(),
            &mint.pubkey(),
        )],
        &[&funder],
    )
    .await;

    for (label, target) in [
        ("garbage", Pubkey::new_unique()),
        ("vesting token account", f.vesting_token.pubkey()),
    ] {
        let err = send_expect_err(
            &mut ctx,
            &[change_destination(
                &vesting_id,
                &f.vesting_acct,
                &beneficiary.pubkey(),
                &destination.pubkey(),
                &target,
                f.seeds,
            )
            .unwrap()],
            &[&beneficiary],
        )
        .await;
        println!("REGRESSION change_destination to {} rejected: {}", label, err);
    }

    let wrong_mint_dest =
        make_token_account(&mut ctx, &other_mint.pubkey(), &beneficiary.pubkey()).await;
    let err = send_expect_err(
        &mut ctx,
        &[change_destination(
            &vesting_id,
            &f.vesting_acct,
            &beneficiary.pubkey(),
            &destination.pubkey(),
            &wrong_mint_dest.pubkey(),
            f.seeds,
        )
        .unwrap()],
        &[&beneficiary],
    )
    .await;
    println!("REGRESSION change_destination to wrong mint rejected: {}", err);

    // Destination in the header is unchanged and Unlock still pays out.
    send(
        &mut ctx,
        &[unlock(
            &vesting_id,
            &spl_token::id(),
            &solana_sdk::sysvar::clock::id(),
            &f.vesting_acct,
            &f.vesting_token.pubkey(),
            &destination.pubkey(),
            f.seeds,
        )
        .unwrap()],
        &[],
    )
    .await;
    assert_eq!(token_amount(&mut ctx, &destination.pubkey()).await, 500);
}
