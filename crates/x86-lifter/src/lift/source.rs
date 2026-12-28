use aarch64_ir::{GuestSource, SourceId};
use iced_x86::{Code, FlowControl, Instruction};

use crate::support::{is_next_ip_branch, validate_instruction_with_class};
use crate::{InstClass, LiftError, SoftwareInterruptAbi};

use super::BlockBuilder;

#[inline]
pub(super) fn add(
    block: &mut BlockBuilder<'_>,
    instruction: &Instruction,
    index: usize,
    count: usize,
    expected_ip: &mut u64,
    abi: SoftwareInterruptAbi,
) -> Result<(SourceId, InstClass, bool), LiftError> {
    add_with_options(block, instruction, index, count, expected_ip, abi, false)
}

#[inline]
pub(super) fn add_inlined(
    block: &mut BlockBuilder<'_>,
    instruction: &Instruction,
    index: usize,
    count: usize,
    expected_ip: &mut u64,
    abi: SoftwareInterruptAbi,
) -> Result<(SourceId, InstClass, bool), LiftError> {
    add_with_options(block, instruction, index, count, expected_ip, abi, true)
}

#[inline]
fn add_with_options(
    block: &mut BlockBuilder<'_>,
    instruction: &Instruction,
    index: usize,
    count: usize,
    expected_ip: &mut u64,
    abi: SoftwareInterruptAbi,
    allow_conditional_branch: bool,
) -> Result<(SourceId, InstClass, bool), LiftError> {
    if instruction.code() == Code::INVALID || instruction.len() == 0 {
        return Err(LiftError::InvalidInstruction {
            ip: instruction.ip(),
        });
    }
    if instruction.ip() != *expected_ip {
        return Err(LiftError::SourceGap {
            expected: *expected_ip,
            actual: instruction.ip(),
        });
    }
    let flow = abi.flow_control(instruction);
    if index + 1 != count
        && flow != FlowControl::Next
        && !is_next_ip_branch(instruction)
        && !(allow_conditional_branch && flow == FlowControl::ConditionalBranch)
    {
        return Err(LiftError::NonTerminalControlFlow {
            ip: instruction.ip(),
            code: instruction.code(),
        });
    }
    let class = abi.instruction_class(instruction);
    let Some(has_static_trap) = validate_instruction_with_class(instruction, class) else {
        return Err(LiftError::UnsupportedInstruction {
            ip: instruction.ip(),
            code: instruction.code(),
        });
    };

    let source = block.add_source(GuestSource::new(instruction.ip()))?;
    *expected_ip = instruction.next_ip();
    Ok((source, class, has_static_trap))
}
