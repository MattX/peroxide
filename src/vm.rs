use std::cell::RefCell;
use std::mem;

use arena::Arena;
use environment::Environment;
use std::rc::Rc;
use value::Value;
use value::Value::AllocationValues;

pub struct VirtualMachine<'a> {
    stack: Vec<Value>,
    global_env: Vec<Value>,
    env: Rc<AllocationFrame>,
    val: Value,
    fun: Option<Closure>,
    arg1: Value,
    arg2: Value,
    pc: usize,
    predefined: &'a [Value],
    constants: &'a [usize],
    program: &'a [Operation],
    arena: &'a mut Arena,
}

#[derive(Debug, PartialEq)]
pub struct AllocationFrame {
    parent: Option<Rc<AllocationFrame>>,
    values: RefCell<Vec<Value>>,
}

impl AllocationFrame {
    fn get_parent(&self) -> Rc<Self> {
        self.parent.clone().unwrap()
    }

    pub fn shallow_get(&self, idx: usize) -> Value {
        self.values.borrow()[idx].clone()
    }

    pub fn shallow_set(&self, idx: usize, value: Value) {
        self.values.borrow_mut()[idx] = value;
    }

    pub fn deep_get(&self, arena: &Arena, depth: usize, idx: usize) -> Value {
        match depth {
            0 => self.shallow_get(idx),
            _ => self.get_parent().deep_get(arena, depth, idx),
        }
    }

    pub fn deep_set(&self, arena: &Arena, depth: usize, idx: usize, value: Value) {
        match depth {
            0 => self.shallow_set(idx, value),
            _ => self.get_parent().deep_set(arena, depth, idx, value),
        }
    }

    pub fn extend(frame: &Rc<Self>, v: Value) -> Rc<Self> {
        if let Value::AllocationValues(allocation_values) = v {
            Rc::new(AllocationFrame {
                parent: Some(frame.clone()),
                values: RefCell::new(allocation_values),
            })
        } else {
            panic!("Death has come upon us.");
        }
    }

    /// Packs the variable arguments into a list
    pub fn listify(&self, arena: &mut Arena, arity_plus_one: usize) {
        let to_pack = self.values.borrow_mut().split_off(arity_plus_one);
        let to_pack_ref: Vec<_> = to_pack.into_iter().map(|x| arena.intern(x)).collect();
        let listified_ref = Value::from_vec(arena, &to_pack_ref);
        let listified = arena.value_ref(listified_ref).clone();
        self.values.borrow_mut()[arity_plus_one] = listified;
    }

    pub fn new(parent: Option<Rc<AllocationFrame>>, size: usize) -> Self {
        AllocationFrame {
            parent,
            values: RefCell::new(Vec::with_capacity(size)),
        }
    }
}

impl Default for AllocationFrame {
    fn default() -> Self {
        AllocationFrame {
            parent: None,
            values: RefCell::new(Vec::new())
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct Closure {
    pub offset: usize,
    pub closed_environment: Rc<AllocationFrame>
}

impl Closure {
    pub fn invoke(&self, tail: bool) {
        unimplemented!()
    }
}


#[derive(Debug)]
pub enum Operation {
    ShallowArgumentRef(usize),
    DeepArgumentRef { depth: usize, idx: usize },
    GlobalRef(usize),
    CheckedGlobalRef(usize),
    Constant(usize),
    Predefined(usize),
    Finish,
    SetShallowArgument(usize),
    SetDeepArgument { depth: usize, idx: usize },
    SetGlobal(usize),
    Goto(usize),
    JumpFalse(usize),
    ExtendEnv,
    UnlinkEnv,
    PushValue,
    PopArg1,
    PopArg2,
    PreserveEnv,
    RestoreEnv,
    PopFunction,
    CreateClosure(usize),
    Return,
    PackFrame(usize),
    FunctionInvoke,
    FunctionGoto,
    PopConsFrame(usize),
    AllocateFrame(usize),
    AllocateDottedFrame(usize),
    PopFrame(usize),
    ArityCheck(usize),
    ArityGreaterCheck(usize),
}

impl<'a> VirtualMachine<'a> {
    pub fn new(
        arena: &'a mut Arena,
        predefined: &'a [Value],
        program: &'a [Operation],
        constants: &'a [usize],
    ) -> Self {
        VirtualMachine {
            stack: Vec::new(),
            global_env: Vec::new(),
            env: Rc::new(AllocationFrame {
                parent: None,
                values: RefCell::new(Vec::new()),
            }),
            val: Value::Unspecific,
            fun: None,
            arg1: Value::Unspecific,
            arg2: Value::Unspecific,
            pc: 0,
            predefined,
            constants,
            program,
            arena,
        }
    }

    pub fn run(&mut self) -> Value {
        while self.run_one() {}
        self.val.clone()
    }

    pub fn run_one(&mut self) -> bool {
        use self::Operation::*;
        let instr = &self.program[self.pc];

        match *instr {
            ShallowArgumentRef(idx) => self.val = self.env.shallow_get(idx),
            DeepArgumentRef { depth, idx } => self.val = self.env.deep_get(self.arena, depth, idx),
            GlobalRef(idx) => self.val = self.global_env[idx].clone(),

            // TODO: Actually check
            CheckedGlobalRef(idx) => self.val = self.global_env[idx].clone(),

            Constant(idx) => self.val = self.arena.value_ref(self.constants[idx]).clone(),
            Predefined(idx) => self.val = self.predefined[idx].clone(),
            Finish => (),

            // TODO: remove .clones() by using replace
            SetShallowArgument(idx) => self.env.shallow_set(idx, self.val.clone()),
            SetDeepArgument { depth, idx } => {
                self.env.deep_set(self.arena, depth, idx, self.val.clone())
            }
            SetGlobal(idx) => self.global_env[idx] = self.val.clone(),

            Goto(offset) => self.pc += offset,
            JumpFalse(offset) => {
                if !self.val.truthy() {
                    self.pc += offset
                }
            }
            ExtendEnv => {
                let val = mem::replace(&mut self.val, Value::Unspecific);
                self.env = AllocationFrame::extend(&self.env, val);
            }
            UnlinkEnv => self.env = self.env.get_parent(),
            PushValue => {
                let val = mem::replace(&mut self.val, Value::Unspecific);
                self.stack.push(val);
            },
            PopArg1 => self.arg1 = self.stack.pop().unwrap(),
            PopArg2 => self.arg2 = self.stack.pop().unwrap(),
            PreserveEnv => {
                let env = mem::replace(&mut self.env, Default::default());
                self.stack.push(Value::AllocationFrame(env))
            },
            RestoreEnv => {
                if let Value::AllocationFrame(env) = self.stack.pop().unwrap() {
                    self.env = env;
                } else {
                    panic!("Tried to restore non-allocation frame to environment");
                }
            },
            PopFunction => {
                if let Value::Closure(fun) = self.stack.pop().unwrap() {
                    self.fun = Some(fun);
                } else {
                    panic!("Tried to restore non-closure to fun");
                }
            },
            CreateClosure(offset) => {
                self.val = Value::Closure(Closure {
                    offset,
                    closed_environment: self.env.clone(),
                })
            },
            Return => {
                if let Value::ProgramCounter(pc) = self.stack.pop().unwrap() {
                    self.pc = pc;
                } else {
                    panic!("Tried to restore non-PC to program counter");
                }
            },
            PackFrame(arity) => {
                if let Value::AllocationFrame(ac) = self.val.clone() {
                    ac.listify(self.arena, arity + 1)
                } else {
                    panic!("Tried to pack frame on non-allocation frame");
                }
            },
            FunctionInvoke => self.fun.clone().map(|f| f.invoke(false)).unwrap(),
            FunctionGoto => self.fun.clone().map(|f| f.invoke(true)).unwrap(),
            PopConsFrame(arity) => unimplemented!(),
            AllocateFrame(arity_plus_one) => {
                self.val = Value::AllocationFrame(Rc::new(AllocationFrame::new(None, arity_plus_one)));
            },
            AllocateDottedFrame(arity) => unimplemented!(),
            PopFrame(rank) => unimplemented!(),
            ArityCheck(arity_plus_one) => {
                if let Value::AllocationFrame(ac) = &self.val {
                    let actual_arity = ac.values.borrow().len();
                    if actual_arity != arity_plus_one {
                        panic!("Incorrect arity, got {} but expected {}.", actual_arity, arity_plus_one);
                    }
                } else {
                    panic!("Tried to pack frame on non-allocation frame");
                }
            },
            ArityGreaterCheck(arity_plus_one) => {
                if let Value::AllocationFrame(ac) = &self.val {
                    let actual_arity = ac.values.borrow().len();
                    if actual_arity < arity_plus_one {
                        panic!("Incorrect arity, got {} but expected >={}.", actual_arity, arity_plus_one);
                    }
                } else {
                    panic!("Tried to pack frame on non-allocation frame");
                }
            },
        }

        self.pc += 1;

        // Treat the Finish case here to avoid having to return a boolean from above.
        if let Finish = *instr {
            true
        } else {
            false
        }
    }
}
