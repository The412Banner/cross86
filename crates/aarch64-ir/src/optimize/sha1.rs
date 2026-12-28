use crate::{
    ArenaId, ElementSize, InstId, Opcode, SuperBlock, ValueId, VectorBinaryKind, VectorBinaryOp,
    VectorBlendMask, VectorConstantKind, VectorShuffleMask,
};

pub(super) fn combine(ir: &mut SuperBlock) {
    for inst in (0..ir.instruction_count()).filter_map(InstId::from_index) {
        match ir.instructions[inst].opcode() {
            Opcode::VectorTableLookup => {
                if let Some(result) = ir.result_id(inst, 0)
                    && let Some(inner) = reverse_input(ir, result)
                    && let Some(input) = reverse_input(ir, inner)
                {
                    ir.replace_with_alias(inst, result, input);
                }
            }
            Opcode::Sha1Hash => fold_hash(ir, inst),
            Opcode::Sha1Rounds => fuse_rounds(ir, inst),
            _ => {}
        }
    }
}

fn producer(ir: &SuperBlock, value: ValueId, opcode: Opcode) -> Option<InstId> {
    let (inst, 0) = ir.defining_instruction(value)? else {
        return None;
    };
    (ir.instructions[inst].opcode() == opcode).then_some(inst)
}

fn constant(ir: &SuperBlock, value: ValueId) -> Option<VectorConstantKind> {
    let inst = producer(ir, value, Opcode::VectorConstant)?;
    VectorConstantKind::decode(ir.instructions[inst].aux())
}

fn reverse_input(ir: &SuperBlock, value: ValueId) -> Option<ValueId> {
    let inst = producer(ir, value, Opcode::VectorTableLookup)?;
    let &[input, indices] = ir.operands(inst)? else {
        return None;
    };
    if constant(ir, indices)? != VectorConstantKind::ReverseDwords {
        return None;
    }
    ir.resolve_alias(input)
}

fn shuffle_dwords(ir: &SuperBlock, value: ValueId) -> Option<(ValueId, VectorShuffleMask)> {
    let inst = producer(ir, value, Opcode::VectorShuffle)?;
    let mask = VectorShuffleMask::decode(ir.instructions[inst].aux())?;
    if mask.element() != ElementSize::I32 {
        return None;
    }
    Some((ir.resolve_alias(*ir.operands(inst)?.first()?)?, mask))
}

fn fold_hash(ir: &mut SuperBlock, hash: InstId) {
    let Some(&[shuffle]) = ir.operands(hash) else {
        return;
    };
    let Some((reversed, mask)) = shuffle_dwords(ir, shuffle) else {
        return;
    };
    if mask.lane(0) != Some(3) {
        return;
    }
    let Some(original) = reverse_input(ir, reversed) else {
        return;
    };
    if ir.use_count(reversed) == Some(1)
        && ir.resolve_alias(shuffle).and_then(|v| ir.use_count(v)) == Some(1)
        && let Some((lookup, _)) = ir.defining_instruction(reversed)
        && let Some(result) = ir.result_id(hash, 0)
        && ir.replace_with_operands(lookup, Opcode::Sha1Hash, &[original], 0)
    {
        ir.replace_with_alias(hash, result, reversed);
    } else {
        ir.replace_operand(hash, 0, original);
    }
}

fn add_dwords(ir: &SuperBlock, value: ValueId) -> Option<(InstId, [ValueId; 2])> {
    let inst = producer(ir, value, Opcode::VectorBinary)?;
    let op = VectorBinaryOp::decode(ir.instructions[inst].aux())?;
    if op != VectorBinaryOp::new(VectorBinaryKind::Add, ElementSize::I32) {
        return None;
    }
    let &[lhs, rhs] = ir.operands(inst)? else {
        return None;
    };
    Some((inst, [ir.resolve_alias(lhs)?, ir.resolve_alias(rhs)?]))
}

fn next_inputs(ir: &SuperBlock, value: ValueId) -> Option<(ValueId, ValueId)> {
    let blend = producer(ir, value, Opcode::VectorBlend)?;
    let mask = VectorBlendMask::decode(ir.instructions[blend].aux())?;
    if mask != VectorBlendMask::new(ElementSize::I32, 0b1000) {
        return None;
    }
    let &[msg, sum] = ir.operands(blend)? else {
        return None;
    };
    let (_, [lhs, rhs]) = add_dwords(ir, sum)?;
    let msg = ir.resolve_alias(msg)?;
    let dup = if lhs == msg {
        rhs
    } else if rhs == msg {
        lhs
    } else {
        return None;
    };
    let (e, mask) = shuffle_dwords(ir, dup)?;
    if mask != VectorShuffleMask::new(ElementSize::I32, &[0; 4])? {
        return None;
    }
    producer(ir, e, Opcode::Sha1Hash)?;
    Some((msg, e))
}

fn round_constant(ir: &SuperBlock, value: ValueId) -> bool {
    use VectorConstantKind::*;
    matches!(
        constant(ir, value),
        Some(Sha1Round0 | Sha1Round1 | Sha1Round2 | Sha1Round3)
    )
}

fn fuse_rounds(ir: &mut SuperBlock, rounds: InstId) {
    let Some(&[_, zero, wk]) = ir.operands(rounds) else {
        return;
    };
    if producer(ir, zero, Opcode::VectorZero).is_none() {
        return;
    }
    let Some(wk) = ir.resolve_alias(wk) else {
        return;
    };
    let Some((add, operands)) = add_dwords(ir, wk) else {
        return;
    };
    if ir.use_count(wk) != Some(1) {
        return;
    }
    let index = if round_constant(ir, operands[1]) {
        0
    } else if round_constant(ir, operands[0]) {
        1
    } else {
        return;
    };
    let reversed = operands[index];
    let Some((msg, e)) = reverse_input(ir, reversed).and_then(|next| next_inputs(ir, next)) else {
        return;
    };
    if let Some(original) = reverse_input(ir, msg) {
        ir.replace_operand(add, index, original);
    } else if ir.use_count(reversed) == Some(1)
        && let Some((lookup, _)) = ir.defining_instruction(reversed)
    {
        ir.replace_operand(lookup, 0, msg);
    } else {
        return;
    }
    ir.replace_operand(rounds, 1, e);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockBuilder, BuildError, ExitReason, ExitTarget, GuestMode, GuestSource, Sha1RoundKind,
        SourceId, StateSlot, SuperBlockBuilder, Type, optimize, verify,
    };

    fn optimized<T>(
        emit: impl FnOnce(&mut BlockBuilder<'_, crate::Open>, SourceId) -> Result<T, BuildError>,
    ) -> Result<(SuperBlock, T), BuildError> {
        let mut builder = SuperBlockBuilder::new(GuestMode::X86_64)?;
        let source = builder.add_source(GuestSource::new(0x1000))?;
        let mut block = builder.block(builder.entry())?;
        let values = emit(&mut block, source)?;
        block.exit(Some(source), ExitReason::Direct, ExitTarget::Guest(0x2000))?;
        let mut ir = builder.finish()?;
        optimize(&mut ir, true);
        verify(&ir).map_err(BuildError::Verification)?;
        Ok((ir, values))
    }

    fn count(ir: &SuperBlock, opcode: Opcode) -> usize {
        ir.instructions()
            .filter(|(_, op)| op.opcode() == opcode)
            .count()
    }

    fn inputs(ir: &SuperBlock, value: ValueId) -> &[ValueId] {
        ir.defining_instruction(value)
            .and_then(|(inst, _)| ir.operands(inst))
            .unwrap_or_else(|| panic!("missing definition for {value:?}"))
    }

    #[test]
    fn reverse_pairs_cancel_across_copies_but_other_tables_remain() -> Result<(), BuildError> {
        let (ir, (input, output, other)) = optimized(|b, s| {
            let input = b.read_state(s, Type::V128, StateSlot::Vector(0))?;
            let reverse = b.vector_constant(s, VectorConstantKind::ReverseDwords)?;
            let swizzle = b.vector_constant(s, VectorConstantKind::AesKeyGenSwizzle)?;
            let first = b.vector_table_lookup(s, input, reverse, Type::V128)?;
            let copy = b.copy(s, first, Type::V128)?;
            let output = b.vector_table_lookup(s, copy, reverse, Type::V128)?;
            let other = b.vector_table_lookup(s, first, swizzle, Type::V128)?;
            b.write_state(s, output, StateSlot::Vector(1))?;
            b.write_state(s, other, StateSlot::Vector(2))?;
            Ok((input, output, other))
        })?;
        assert_eq!(ir.resolve_alias(output), Some(input));
        assert_eq!(count(&ir, Opcode::VectorTableLookup), 2);
        assert_eq!(reverse_input(&ir, inputs(&ir, other)[0]), Some(input));
        Ok(())
    }

    #[test]
    fn hash_only_reads_the_first_shuffled_word() -> Result<(), BuildError> {
        for (lanes, keep_reverse, keep_shuffle) in [
            ([3; 4], false, false),
            ([3; 4], true, false),
            ([3, 0, 2, 1], false, true),
            ([2; 4], false, false),
        ] {
            let (ir, [input, reversed, shuffled, hash]) = optimized(|b, s| {
                let input = b.read_state(s, Type::V128, StateSlot::Vector(0))?;
                let indices = b.vector_constant(s, VectorConstantKind::ReverseDwords)?;
                let reversed = b.vector_table_lookup(s, input, indices, Type::V128)?;
                let mask = VectorShuffleMask::new(ElementSize::I32, &lanes)
                    .ok_or(BuildError::OpcodeTypes(Opcode::VectorShuffle))?;
                let shuffled = b.vector_shuffle(s, reversed, Type::V128, mask)?;
                let hash = b.sha1_hash(s, shuffled)?;
                b.write_state(s, hash, StateSlot::Vector(1))?;
                if keep_reverse {
                    b.write_state(s, reversed, StateSlot::Vector(2))?;
                }
                if keep_shuffle {
                    b.write_state(s, shuffled, StateSlot::Vector(3))?;
                }
                Ok([input, reversed, shuffled, hash])
            })?;
            let fold = lanes[0] == 3;
            assert_eq!(inputs(&ir, hash), &[if fold { input } else { shuffled }]);
            assert_eq!(
                count(&ir, Opcode::VectorShuffle),
                usize::from(!fold || keep_shuffle)
            );
            if !fold || keep_shuffle || keep_reverse {
                assert_eq!(reverse_input(&ir, reversed), Some(input));
            } else {
                assert_eq!(count(&ir, Opcode::VectorTableLookup), 0);
                assert_eq!(ir.resolve_alias(hash), Some(reversed));
            }
            if keep_shuffle {
                assert_eq!(inputs(&ir, shuffled), &[reversed]);
            }
        }
        Ok(())
    }

    #[test]
    fn scheduled_message_and_scalar_e_feed_rounds_directly() -> Result<(), BuildError> {
        for swap_sum in [false, true] {
            for swap_wk in [false, true] {
                let (ir, [abcd, e, scheduled, k, wk, result]) = optimized(|b, s| {
                    let abcd = b.read_state(s, Type::V128, StateSlot::Vector(0))?;
                    let words = b.read_state(s, Type::V128, StateSlot::Vector(1))?;
                    let reverse = b.vector_constant(s, VectorConstantKind::ReverseDwords)?;
                    let scheduled = b.sha1_schedule_update1(s, words, abcd)?;
                    let msg = b.vector_table_lookup(s, scheduled, reverse, Type::V128)?;
                    let e = b.sha1_hash(s, abcd)?;
                    let mask = VectorShuffleMask::new(ElementSize::I32, &[0; 4])
                        .ok_or(BuildError::OpcodeTypes(Opcode::VectorShuffle))?;
                    let dup = b.vector_shuffle(s, e, Type::V128, mask)?;
                    let add = VectorBinaryOp::new(VectorBinaryKind::Add, ElementSize::I32);
                    let (lhs, rhs) = if swap_sum { (dup, msg) } else { (msg, dup) };
                    let sum = b.vector_binary(s, lhs, rhs, Type::V128, add)?;
                    let blend = VectorBlendMask::new(ElementSize::I32, 8);
                    let next = b.vector_blend(s, msg, sum, Type::V128, blend)?;
                    let rev = b.vector_table_lookup(s, next, reverse, Type::V128)?;
                    let k = b.vector_constant(s, VectorConstantKind::Sha1Round2)?;
                    let (lhs, rhs) = if swap_wk { (k, rev) } else { (rev, k) };
                    let wk = b.vector_binary(s, lhs, rhs, Type::V128, add)?;
                    let zero = b.vector_zero(s, Type::V128)?;
                    let result = b.sha1_rounds(s, abcd, zero, wk, Sha1RoundKind::Majority)?;
                    b.write_state(s, result, StateSlot::Vector(0))?;
                    Ok([abcd, e, scheduled, k, wk, result])
                })?;
                assert_eq!(inputs(&ir, result), &[abcd, e, wk]);
                let expected = if swap_wk {
                    [k, scheduled]
                } else {
                    [scheduled, k]
                };
                assert_eq!(inputs(&ir, wk), &expected);
                assert_eq!(count(&ir, Opcode::VectorBinary), 1);
                for op in [
                    Opcode::VectorZero,
                    Opcode::VectorShuffle,
                    Opcode::VectorBlend,
                    Opcode::VectorTableLookup,
                ] {
                    assert_eq!(count(&ir, op), 0, "{op:?}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn fusion_preserves_observable_values_and_rejects_near_matches() -> Result<(), BuildError> {
        #[derive(Debug, PartialEq)]
        enum Case {
            LiveNext,
            LiveLookup,
            LiveWk,
            NonzeroE,
            OtherMessage,
            OtherLane,
            OtherBlend,
            OtherWidth,
            OtherHash,
            OtherConstant,
        }
        use Case::*;
        for case in [
            LiveNext,
            LiveLookup,
            LiveWk,
            NonzeroE,
            OtherMessage,
            OtherLane,
            OtherBlend,
            OtherWidth,
            OtherHash,
            OtherConstant,
        ] {
            let (ir, [msg, next, reversed, wk, e, initial, result]) = optimized(|b, s| {
                let abcd = b.read_state(s, Type::V128, StateSlot::Vector(0))?;
                let msg = b.read_state(s, Type::V128, StateSlot::Vector(1))?;
                let e = if case == OtherHash {
                    abcd
                } else {
                    b.sha1_hash(s, abcd)?
                };
                let lanes = if case == OtherLane {
                    [0, 0, 0, 1]
                } else {
                    [0; 4]
                };
                let mask = VectorShuffleMask::new(ElementSize::I32, &lanes)
                    .ok_or(BuildError::OpcodeTypes(Opcode::VectorShuffle))?;
                let dup = b.vector_shuffle(s, e, Type::V128, mask)?;
                let width = if case == OtherWidth {
                    ElementSize::I64
                } else {
                    ElementSize::I32
                };
                let base = if case == OtherMessage { abcd } else { msg };
                let sum = b.vector_binary(
                    s,
                    base,
                    dup,
                    Type::V128,
                    VectorBinaryOp::new(VectorBinaryKind::Add, width),
                )?;
                let blend =
                    VectorBlendMask::new(ElementSize::I32, if case == OtherBlend { 4 } else { 8 });
                let next = b.vector_blend(s, msg, sum, Type::V128, blend)?;
                let indices = b.vector_constant(s, VectorConstantKind::ReverseDwords)?;
                let rev = b.vector_table_lookup(s, next, indices, Type::V128)?;
                let k = if case == OtherConstant {
                    indices
                } else {
                    b.vector_constant(s, VectorConstantKind::Sha1Round0)?
                };
                let add = VectorBinaryOp::new(VectorBinaryKind::Add, ElementSize::I32);
                let wk = b.vector_binary(s, rev, k, Type::V128, add)?;
                let initial = if case == NonzeroE {
                    abcd
                } else {
                    b.vector_zero(s, Type::V128)?
                };
                let result = b.sha1_rounds(s, abcd, initial, wk, Sha1RoundKind::Choose)?;
                b.write_state(s, result, StateSlot::Vector(0))?;
                let live = match case {
                    LiveLookup => rev,
                    LiveWk => wk,
                    _ => next,
                };
                b.write_state(s, live, StateSlot::Vector(2))?;
                Ok([msg, next, rev, wk, e, initial, result])
            })?;
            let fused = case == LiveNext;
            assert_eq!(
                inputs(&ir, result)[1],
                if fused { e } else { initial },
                "{case:?}"
            );
            assert_eq!(inputs(&ir, wk)[0], reversed, "{case:?}");
            assert_eq!(
                inputs(&ir, reversed)[0],
                if fused { msg } else { next },
                "{case:?}"
            );
            assert_eq!(inputs(&ir, next)[0], msg, "{case:?}");
            assert_eq!(count(&ir, Opcode::VectorBlend), 1, "{case:?}");
        }
        Ok(())
    }
}
