// Copyright 2018-2020 Matthieu Felix
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::cell::RefCell;

use crate::arena::Arena;
use crate::environment::RcEnv;
use crate::heap::{MarkStack, PoolPtr, Trace};
use crate::syntax::{Application, Expr, Lambda};
use crate::value::Value;
use crate::vm::Instruction;

/// A unit of code corresponding to a function.
#[derive(Debug, PartialEq, Clone)]
pub struct CodeBlock {
    pub name: Option<String>,
    pub required_arg_count: usize,
    pub has_rest_parameter: bool,
    pub instructions: Vec<Instruction>,
    pub constants: Vec<PoolPtr>,
    pub code_blocks: Vec<PoolPtr>,
    pub environment: RcEnv,
}

impl Trace for CodeBlock {
    fn trace(&self, v: &mut MarkStack) {
        for &c in self.constants.iter() {
            v.push(c);
        }
        for &c in self.code_blocks.iter() {
            v.push(c);
        }
    }
}

impl CodeBlock {
    pub fn new(
        name: Option<String>,
        required_arg_count: usize,
        has_rest_parameter: bool,
        environment: RcEnv,
    ) -> Self {
        CodeBlock {
            name,
            required_arg_count,
            has_rest_parameter,
            instructions: vec![],
            constants: vec![],
            code_blocks: vec![],
            environment,
        }
    }

    pub fn push(&mut self, i: Instruction) {
        self.instructions.push(i);
    }

    pub fn replace(&mut self, index: usize, new: Instruction) {
        self.instructions[index] = new;
    }

    pub fn code_size(&self) -> usize {
        self.instructions.len()
    }

    pub fn push_constant(&mut self, c: PoolPtr) -> usize {
        self.constants.push(c);
        self.constants.len() - 1
    }
}

pub fn compile_toplevel(arena: &Arena, tree: &Expr, environment: RcEnv) -> Result<PoolPtr, String> {
    let mut code_block = CodeBlock::new(Some("[toplevel]".into()), 0, false, environment);

    // rooted_vec is a bit of a hack to avoid accidentally GCing code blocks.
    // Why is this needed? CodeBlock objects are immutable once inserted, so we'll have to insert
    // the toplevel one at the very end of the compilation procedure. This means that any sub-
    // CodeBlocks aren't rooted even if they are added to the toplevel CodeBlock's code_blocks
    // array. To alleviate this, we create this additional mutable vector to which we can add
    // items in progress.
    let rooted_vec = arena.insert_rooted(Value::Vector(RefCell::new(vec![])));

    compile(arena, tree, &mut code_block, false, rooted_vec.pp())?;
    code_block.push(Instruction::Finish);
    let code_block_ptr = arena.insert(Value::CodeBlock(Box::new(code_block)));
    // println!("{:?}", code_block_ptr.pretty_print());
    Ok(code_block_ptr)
}

pub fn compile(
    arena: &Arena,
    tree: &Expr,
    code: &mut CodeBlock,
    tail: bool,
    rv: PoolPtr,
) -> Result<(), String> {
    match tree {
        Expr::Quote(q) => {
            let idx = code.push_constant(q.quoted.pp());
            code.push(Instruction::Constant(idx));
        }
        Expr::If(i) => {
            compile(arena, &i.cond, code, false, rv)?;
            let cond_jump = code.code_size();
            code.push(Instruction::UnpatchedJump); // Is rewritten as a conditional jump below
            compile(arena, &i.t, code, tail, rv)?;
            let mut true_end = code.code_size();
            if let Some(ref f) = i.f {
                code.push(Instruction::UnpatchedJump);
                true_end += 1;
                compile(arena, f, code, tail, rv)?;
                let jump_offset = code.code_size() - true_end;
                code.replace(true_end - 1, Instruction::Jump(jump_offset));
            }
            code.replace(cond_jump, Instruction::JumpFalse(true_end - cond_jump - 1));
        }
        Expr::Begin(b) => {
            compile_sequence(arena, &b.expressions, code, tail, rv)?;
        }
        Expr::Set(s) => {
            compile(arena, &s.value, code, false, rv)?;
            code.push(make_set_instruction(s.altitude, s.depth, s.index));
        }
        Expr::Reference(r) => {
            code.push(make_get_instruction(r.altitude, r.depth, r.index));
        }
        Expr::Lambda(l) => {
            code.code_blocks.push(compile_lambda(arena, l, rv)?);
            code.push(Instruction::CreateClosure(code.code_blocks.len() - 1));
        }
        Expr::Application(a) => compile_application(arena, a, code, tail, rv)?,
    };
    Ok(())
}

fn compile_application(
    arena: &Arena,
    a: &Application,
    code: &mut CodeBlock,
    tail: bool,
    rv: PoolPtr,
) -> Result<(), String> {
    if let Expr::Lambda(l) = &a.function {
        // This is an immediately-applied lambda, aka a let. We can directly check the argument count, as
        // well as avoid the need to create a new CodeBlock for the body.
        if !l.has_rest_parameter && l.required_arg_count != a.args.len() {
            return Err(format!(
                "wrong number of arguments to lambda: expected {}, got {}",
                l.required_arg_count,
                a.args.len()
            ));
        } else if l.has_rest_parameter && l.required_arg_count > a.args.len() {
            return Err(format!(
                "wrong number of arguments to lambda: expected at least {}, got {}",
                l.required_arg_count,
                a.args.len()
            ));
        }

        for instr in a.args.iter() {
            compile(arena, instr, code, false, rv)?;
            code.push(Instruction::PushValue);
        }
        code.push(Instruction::CreateFrame(a.args.len()));

        if !tail {
            code.push(Instruction::PreserveEnv);
        }
        if l.has_rest_parameter {
            code.push(Instruction::PackFrame(l.required_arg_count));
        }
        if !l.defines.is_empty() {
            // TODO can I avoid extending the frame, since I already know how many defines there are?
            code.push(Instruction::ExtendFrame(l.defines.len()));
        }
        code.push(Instruction::ExtendEnv);

        if !l.defines.is_empty() {
            compile_sequence(arena, &l.defines, code, false, rv)?;
        }
        compile_sequence(arena, &l.expressions, code, tail, rv)?;

        if !tail {
            code.push(Instruction::RestoreEnv);
        }
    } else {
        compile(arena, &a.function, code, false, rv)?;
        code.push(Instruction::PushValue);
        for instr in a.args.iter() {
            compile(arena, instr, code, false, rv)?;
            code.push(Instruction::PushValue);
        }
        code.push(Instruction::CreateFrame(a.args.len()));
        code.push(Instruction::PopFunction);
        if !tail {
            code.push(Instruction::PreserveEnv);
        }
        code.push(Instruction::FunctionInvoke { tail });
        if !tail {
            code.push(Instruction::RestoreEnv);
        }
    }
    Ok(())
}

fn compile_sequence(
    arena: &Arena,
    expressions: &[Expr],
    code: &mut CodeBlock,
    tail: bool,
    rv: PoolPtr,
) -> Result<(), String> {
    for instr in expressions[..expressions.len() - 1].iter() {
        compile(arena, instr, code, false, rv)?;
    }
    compile(
        arena,
        // This should have been caught at the syntax step.
        expressions.last().expect("empty sequence"),
        code,
        tail,
        rv,
    )
}

fn compile_lambda(arena: &Arena, l: &Lambda, rv: PoolPtr) -> Result<PoolPtr, String> {
    let mut code = CodeBlock::new(
        l.name.clone(),
        l.required_arg_count,
        l.has_rest_parameter,
        l.env.clone(),
    );
    // See `compile_toplevel` for an explanation of rooted_vec
    let rooted_vec = arena.insert_rooted(Value::Vector(RefCell::new(vec![])));

    code.push(Instruction::CheckArity {
        required_arg_count: l.required_arg_count,
        has_rest_parameter: l.has_rest_parameter,
    });
    if l.has_rest_parameter {
        code.push(Instruction::PackFrame(l.required_arg_count));
    }
    if !l.defines.is_empty() {
        code.push(Instruction::ExtendFrame(l.defines.len()));
    }
    code.push(Instruction::ExtendEnv);

    if !l.defines.is_empty() {
        compile_sequence(arena, &l.defines, &mut code, false, rooted_vec.pp())?;
    }
    compile_sequence(arena, &l.expressions, &mut code, true, rooted_vec.pp())?;

    code.push(Instruction::Return);

    let code_block_ptr = arena.insert(Value::CodeBlock(Box::new(code)));
    rv.try_get_vector()
        .unwrap()
        .borrow_mut()
        .push(code_block_ptr);
    // println!("{:?}", code_block_ptr.pretty_print());
    Ok(code_block_ptr)
}

// TODO fix this
fn make_get_instruction(altitude: usize, depth: usize, index: usize) -> Instruction {
    match (altitude, false) {
        (0, true) => Instruction::LoadGlobal { index },
        (0, false) => Instruction::LoadGlobalChecked { index },
        (_, true) => Instruction::LoadLexical { depth, index },
        (_, false) => Instruction::LoadLexicalChecked { depth, index },
    }
}

fn make_set_instruction(altitude: usize, depth: usize, index: usize) -> Instruction {
    match altitude {
        0 => Instruction::StoreGlobal { index },
        _ => Instruction::StoreLexical { depth, index },
    }
}
