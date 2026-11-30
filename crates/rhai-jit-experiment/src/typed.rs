use std::collections::BTreeMap;

use rhai::grain::Program;
use rhai::grain::bytecode::{Chunk, Op};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PoolValue {
    Unit,
    Bool(bool),
    Int(i64),
    /// IEEE-754 bits, retaining Eq even for NaN constants.
    Float(u64),
}

impl PoolValue {
    pub const fn encoded(self) -> i64 {
        match self {
            Self::Unit => 0,
            Self::Bool(value) => value as i64,
            Self::Int(value) => value,
            Self::Float(bits) => i64::from_ne_bytes(bits.to_ne_bytes()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl BinaryOp {
    fn parse(syntax: &str) -> Result<Self, TypedError> {
        match syntax {
            "+" => Ok(Self::Add),
            "-" => Ok(Self::Subtract),
            "*" => Ok(Self::Multiply),
            "/" => Ok(Self::Divide),
            "%" => Ok(Self::Remainder),
            "==" => Ok(Self::Equal),
            "!=" => Ok(Self::NotEqual),
            "<" => Ok(Self::Less),
            "<=" => Ok(Self::LessOrEqual),
            ">" => Ok(Self::Greater),
            ">=" => Ok(Self::GreaterOrEqual),
            _ => Err(TypedError::UnsupportedOperator(syntax.to_owned())),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum TypedOp {
    Constant(PoolValue),
    Unit,
    Boolean(bool),
    LoadLocal(u16),
    StoreLocal(u16),
    AssignLocal { slot: u16, op: Option<BinaryOp> },
    DeclareLocal,
    Pop,
    Jump(u32),
    JumpIfTrue(u32),
    JumpIfFalse(u32),
    Binary(BinaryOp),
    UnwindTo(u16),
    Tick,
    Checkpoint,
    Return,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Instruction {
    pub pc: u32,
    pub op: TypedOp,
}

#[derive(Clone, Debug)]
pub struct TypedChunk {
    pub parameters: usize,
    pub instructions: Vec<Instruction>,
    pc_to_index: BTreeMap<u32, usize>,
    pub(crate) parameter_kinds: Vec<ValueKind>,
    pub(crate) return_kind: ValueKind,
    states: Vec<Option<TypeState>>,
}

#[derive(Debug, Error)]
pub enum TypedError {
    #[error("constant pool index {0} is missing")]
    MissingConstant(u32),
    #[error("operator pool index {0} is missing")]
    MissingOperator(u32),
    #[error("assignment operator pool index {0} is missing")]
    MissingAssignOperator(u32),
    #[error("unsupported Grain instruction at bytecode pc {pc}: {op:?}")]
    UnsupportedInstruction { pc: usize, op: Op },
    #[error("unsupported typed operator `{0}`")]
    UnsupportedOperator(String),
    #[error("local slot {slot} is outside a scope containing {len} values")]
    MissingLocal { slot: usize, len: usize },
    #[error("jump target {0} is not an instruction in this function")]
    MissingTarget(u32),
    #[error("the typed function returned without a value")]
    MissingReturnValue,
    #[error("typed specialization expected {expected} at bytecode pc {pc}, found {actual}")]
    TypeMismatch {
        pc: u32,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("control-flow paths carry different typed state into bytecode pc {0}")]
    TypeMerge(u32),
}

pub(crate) fn instructions(
    program: &Program<'_>,
    chunk: Chunk,
) -> Result<Vec<Instruction>, TypedError> {
    chunk
        .ops(program.code())
        .map(|(pc, op)| lower_op(pc, op, program))
        .collect()
}

pub(crate) fn specialize(
    instructions: Vec<Instruction>,
    parameters: &[ValueKind],
) -> Result<TypedChunk, TypedError> {
    let pc_to_index = instructions
        .iter()
        .enumerate()
        .map(|(index, instruction)| (instruction.pc, index))
        .collect();

    let mut chunk = TypedChunk {
        parameters: parameters.len(),
        instructions,
        pc_to_index,
        parameter_kinds: parameters.to_vec(),
        return_kind: ValueKind::Unit,
        states: Vec::new(),
    };
    chunk.states = validate_types(&chunk)?;
    let mut returns =
        chunk
            .instructions
            .iter()
            .zip(&chunk.states)
            .filter_map(|(instruction, state)| {
                matches!(instruction.op, TypedOp::Return)
                    .then(|| state.as_ref()?.stack.last().copied())
                    .flatten()
            });
    chunk.return_kind = returns.next().ok_or(TypedError::MissingReturnValue)?;
    if returns.any(|kind| kind != chunk.return_kind) {
        return Err(TypedError::TypeMerge(chunk.instructions[0].pc));
    }
    Ok(chunk)
}

fn lower_op(pc: usize, op: Op, program: &Program<'_>) -> Result<Instruction, TypedError> {
    let typed = match op {
        Op::Const(index) => TypedOp::Constant(
            program
                .constant(index)
                .and_then(pool_value)
                .ok_or(TypedError::MissingConstant(index))?,
        ),
        Op::Unit => TypedOp::Unit,
        Op::Bool(value) => TypedOp::Boolean(value),
        Op::LoadLocal(slot) => TypedOp::LoadLocal(slot),
        Op::StoreLocal {
            slot,
            is_const: false,
        } => TypedOp::StoreLocal(slot),
        Op::AssignLocal { slot, op, .. } => TypedOp::AssignLocal {
            slot,
            op: op
                .map(|index| {
                    let (_, operator) = program
                        .assignment_tokens(index)
                        .ok_or(TypedError::MissingAssignOperator(index))?;
                    BinaryOp::parse(operator.literal_syntax())
                })
                .transpose()?,
        },
        Op::DeclareLocal {
            is_const: false, ..
        } => TypedOp::DeclareLocal,
        Op::Pop => TypedOp::Pop,
        Op::Jump(target) => TypedOp::Jump(target),
        Op::JumpIfTrue { target } => TypedOp::JumpIfTrue(target),
        Op::JumpIfFalse { target } => TypedOp::JumpIfFalse(target),
        Op::Call {
            argc: 2,
            op: Some(index),
            capture_parent_scope: false,
            ..
        } => TypedOp::Binary(BinaryOp::parse(
            program
                .token(index)
                .ok_or(TypedError::MissingOperator(index))?
                .literal_syntax(),
        )?),
        Op::UnwindTo(depth) => TypedOp::UnwindTo(depth),
        Op::Tick => TypedOp::Tick,
        Op::Checkpoint => TypedOp::Checkpoint,
        Op::Return => TypedOp::Return,
        op => return Err(TypedError::UnsupportedInstruction { pc, op }),
    };
    Ok(Instruction {
        pc: u32::try_from(pc).map_err(|_| TypedError::MissingTarget(u32::MAX))?,
        op: typed,
    })
}

fn pool_value(value: &rhai::Dynamic) -> Option<PoolValue> {
    if value.is_shared() || value.is_read_only() {
        return None;
    }
    if value.is_unit() {
        Some(PoolValue::Unit)
    } else if let Ok(value) = value.as_bool() {
        Some(PoolValue::Bool(value))
    } else if let Ok(value) = value.as_int() {
        Some(PoolValue::Int(value))
    } else {
        value
            .as_float()
            .ok()
            .map(|value| PoolValue::Float(value.to_bits()))
    }
}

impl TypedChunk {
    pub(crate) fn max_locals(&self) -> usize {
        self.states
            .iter()
            .flatten()
            .map(|state| state.locals.len())
            .max()
            .unwrap_or(self.parameters)
    }
    pub(crate) fn binary_kinds(&self, index: usize) -> Option<(ValueKind, ValueKind)> {
        let state = self.states.get(index)?.as_ref()?;
        match self.instructions.get(index)?.op {
            TypedOp::Binary(_) => Some((
                *state.stack.get(state.stack.len().checked_sub(2)?)?,
                *state.stack.last()?,
            )),
            TypedOp::AssignLocal { slot, op: Some(_) } => {
                Some((*state.locals.get(usize::from(slot))?, *state.stack.last()?))
            }
            _ => None,
        }
    }
    fn target(&self, pc: u32) -> Result<usize, TypedError> {
        self.pc_to_index
            .get(&pc)
            .copied()
            .ok_or(TypedError::MissingTarget(pc))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ValueKind {
    Unit,
    Bool,
    Int,
    Float,
}

impl ValueKind {
    pub fn of(value: &rhai::Dynamic) -> Option<Self> {
        if value.is_shared() || value.is_read_only() {
            return None;
        }
        if value.is_unit() {
            Some(Self::Unit)
        } else if value.as_bool().is_ok() {
            Some(Self::Bool)
        } else if value.as_int().is_ok() {
            Some(Self::Int)
        } else if value.as_float().is_ok() {
            Some(Self::Float)
        } else {
            None
        }
    }

    pub(crate) fn encode(self, value: &rhai::Dynamic) -> Option<i64> {
        if value.is_shared() || value.is_read_only() {
            return None;
        }
        match self {
            Self::Unit => value.is_unit().then_some(0),
            Self::Bool => value.as_bool().ok().map(i64::from),
            Self::Int => value.as_int().ok(),
            Self::Float => value
                .as_float()
                .ok()
                .map(|value| i64::from_ne_bytes(value.to_bits().to_ne_bytes())),
        }
    }

    pub(crate) fn decode(self, bits: i64) -> rhai::Dynamic {
        match self {
            Self::Unit => rhai::Dynamic::UNIT,
            Self::Bool => (bits != 0).into(),
            Self::Int => bits.into(),
            Self::Float => f64::from_bits(u64::from_ne_bytes(bits.to_ne_bytes())).into(),
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Unit => "unit",
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
        }
    }
}

impl From<PoolValue> for ValueKind {
    fn from(value: PoolValue) -> Self {
        match value {
            PoolValue::Unit => Self::Unit,
            PoolValue::Bool(_) => Self::Bool,
            PoolValue::Int(_) => Self::Int,
            PoolValue::Float(_) => Self::Float,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TypeState {
    locals: Vec<ValueKind>,
    stack: Vec<ValueKind>,
}

fn validate_types(chunk: &TypedChunk) -> Result<Vec<Option<TypeState>>, TypedError> {
    let mut states = vec![None; chunk.instructions.len()];
    if states.is_empty() {
        return Ok(states);
    }
    states[0] = Some(TypeState {
        locals: chunk.parameter_kinds.clone(),
        stack: Vec::new(),
    });
    let mut pending = std::collections::VecDeque::from([0_usize]);

    while let Some(index) = pending.pop_front() {
        let instruction = &chunk.instructions[index];
        let mut state = states[index]
            .clone()
            .ok_or(TypedError::MissingTarget(instruction.pc))?;
        apply_type(&mut state, instruction)?;

        let mut successors = Vec::with_capacity(2);
        match instruction.op {
            TypedOp::Jump(target) => successors.push(chunk.target(target)?),
            TypedOp::JumpIfTrue(target) | TypedOp::JumpIfFalse(target) => {
                successors.push(chunk.target(target)?);
                if index + 1 < chunk.instructions.len() {
                    successors.push(index + 1);
                }
            }
            TypedOp::Return => {}
            _ if index + 1 < chunk.instructions.len() => successors.push(index + 1),
            _ => {}
        }

        for successor in successors {
            match &states[successor] {
                Some(existing) if *existing != state => {
                    return Err(TypedError::TypeMerge(chunk.instructions[successor].pc));
                }
                Some(_) => {}
                None => {
                    states[successor] = Some(state.clone());
                    pending.push_back(successor);
                }
            }
        }
    }
    Ok(states)
}

fn apply_type(state: &mut TypeState, instruction: &Instruction) -> Result<(), TypedError> {
    match instruction.op {
        TypedOp::Constant(value) => state.stack.push(value.into()),
        TypedOp::Unit => state.stack.push(ValueKind::Unit),
        TypedOp::Boolean(_) => state.stack.push(ValueKind::Bool),
        TypedOp::LoadLocal(slot) => {
            let value = type_local(&state.locals, slot, instruction.pc)?;
            state.stack.push(value);
        }
        TypedOp::StoreLocal(slot) => {
            let value = type_pop(&mut state.stack, instruction.pc)?;
            *type_local_mut(&mut state.locals, slot, instruction.pc)? = value;
        }
        TypedOp::AssignLocal { slot, op } => {
            let right = type_pop(&mut state.stack, instruction.pc)?;
            let target = type_local_mut(&mut state.locals, slot, instruction.pc)?;
            if let Some(op) = op {
                // Mixed compound assignment can dispatch through Rhai's
                // registered assignment operator instead of a primitive fast path.
                require(right, *target, instruction.pc)?;
                *target = binary_kind(op, *target, right, instruction.pc)?;
            } else {
                *target = right;
            }
        }
        TypedOp::DeclareLocal => {
            state
                .locals
                .push(type_pop(&mut state.stack, instruction.pc)?);
        }
        TypedOp::Pop => {
            let _ = type_pop(&mut state.stack, instruction.pc)?;
        }
        TypedOp::Jump(_) | TypedOp::Tick | TypedOp::Checkpoint => {}
        TypedOp::JumpIfTrue(_) | TypedOp::JumpIfFalse(_) => {
            let condition = type_pop(&mut state.stack, instruction.pc)?;
            require(condition, ValueKind::Bool, instruction.pc)?;
        }
        TypedOp::Binary(op) => {
            let right = type_pop(&mut state.stack, instruction.pc)?;
            let left = type_pop(&mut state.stack, instruction.pc)?;
            state
                .stack
                .push(binary_kind(op, left, right, instruction.pc)?);
        }
        TypedOp::UnwindTo(depth) => {
            if depth as usize > state.locals.len() {
                return Err(TypedError::MissingLocal {
                    slot: depth as usize,
                    len: state.locals.len(),
                });
            }
            state.locals.truncate(depth as usize);
        }
        TypedOp::Return => {
            let _ = type_pop(&mut state.stack, instruction.pc)?;
            if let Some(extra) = state.stack.last().copied() {
                return Err(TypedError::TypeMismatch {
                    pc: instruction.pc,
                    expected: "empty operand stack after return value",
                    actual: extra.name(),
                });
            }
        }
    }
    Ok(())
}

fn type_pop(stack: &mut Vec<ValueKind>, pc: u32) -> Result<ValueKind, TypedError> {
    stack.pop().ok_or(TypedError::TypeMismatch {
        pc,
        expected: "operand",
        actual: "empty stack",
    })
}

fn binary_kind(
    op: BinaryOp,
    left: ValueKind,
    right: ValueKind,
    pc: u32,
) -> Result<ValueKind, TypedError> {
    if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual) && left == right {
        return Ok(ValueKind::Bool);
    }
    if !matches!(left, ValueKind::Int | ValueKind::Float)
        || !matches!(right, ValueKind::Int | ValueKind::Float)
    {
        return Err(TypedError::TypeMismatch {
            pc,
            expected: "numeric operands",
            actual: left.name(),
        });
    }
    let kind = if left == ValueKind::Float || right == ValueKind::Float {
        ValueKind::Float
    } else {
        ValueKind::Int
    };
    match op {
        BinaryOp::Remainder if kind == ValueKind::Float => {
            Err(TypedError::UnsupportedOperator("floating remainder".into()))
        }
        BinaryOp::Add
        | BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Remainder => Ok(kind),
        _ => Ok(ValueKind::Bool),
    }
}

fn type_local(locals: &[ValueKind], slot: u16, pc: u32) -> Result<ValueKind, TypedError> {
    locals
        .get(slot as usize)
        .copied()
        .ok_or(TypedError::TypeMismatch {
            pc,
            expected: "declared local",
            actual: "missing local",
        })
}

fn type_local_mut(
    locals: &mut [ValueKind],
    slot: u16,
    pc: u32,
) -> Result<&mut ValueKind, TypedError> {
    locals
        .get_mut(slot as usize)
        .ok_or(TypedError::TypeMismatch {
            pc,
            expected: "declared local",
            actual: "missing local",
        })
}

fn require(actual: ValueKind, expected: ValueKind, pc: u32) -> Result<(), TypedError> {
    if actual == expected {
        Ok(())
    } else {
        Err(TypedError::TypeMismatch {
            pc,
            expected: expected.name(),
            actual: actual.name(),
        })
    }
}
