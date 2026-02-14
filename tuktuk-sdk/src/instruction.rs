use solana_sdk::instruction::Instruction;
use solana_sdk::signature::Keypair;

pub struct InstructionBundle {
    pub instructions: Vec<Instruction>,
    pub signers: Vec<Keypair>,
}
