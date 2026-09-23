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

//! Environments are split into two parts for performance reasons:
//!  * The `BindingEnvironment` struct holds a mapping of names to (depth, index) coordinates. It's used
//!    at compilation time.
//!  * The `ActivationFrame` struct holds a mapping of (depth, index) coordinates to locations
//!    in the Arena. It's used at runtime.
//!
//! By convention, depth refers to the distance to the current environment (so 0 is the most
//! local environment), and altitude refers to the distance to the global environment (so 0 is
//! the global environment).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::{Debug, Error, Formatter};
use std::option::Option;
use std::rc::Rc;

use crate::arena::Arena;
use crate::heap::{PoolPtr, RootPtr};

pub struct BindingEnvironment {
    parent: Option<Rc<RefCell<BindingEnvironment>>>,

    // The value can be a none to hide a value defined in a parent environment.
    bindings: HashMap<String, Option<Binding>>,

    /// Map of (altitude, index) to variable name.
    variable_names: HashMap<(usize, usize), String>,
}

impl PartialEq for BindingEnvironment {
    fn eq(&self, _other: &Self) -> bool {
        panic!("Comparing environments")
    }
}

impl Debug for BindingEnvironment {
    fn fmt(&self, f: &mut Formatter) -> Result<(), Error> {
        if let Some(ref p) = self.parent {
            write!(f, "{:?} ← {:?}", p.borrow(), self.bindings.keys())
        } else {
            write!(f, "<toplevel>")
        }
    }
}

#[derive(Debug, Clone)]
pub enum Binding {
    Macro(Macro),
    Variable(VariableBinding),
}

#[derive(Debug, Clone)]
pub struct VariableBinding {
    pub altitude: usize,
    pub index: usize,
    pub initialized: bool,
}

#[derive(Clone)]
pub struct Macro {
    pub lambda: RootPtr,
    pub definition_environment: RcEnv,
}

impl std::fmt::Debug for Macro {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        // hide the environment field to avoid environment -> macro -> environment reference loops
        write!(f, "Macro{{Lambda={:?}}}", self.lambda)
    }
}

impl BindingEnvironment {
    pub fn new(parent: Option<Rc<RefCell<BindingEnvironment>>>) -> Self {
        BindingEnvironment {
            parent,
            bindings: HashMap::new(),
            variable_names: HashMap::new(),
        }
    }

    /// Define a new variable. The variable will be added to the topmost environment frame, and
    /// may shadow a variable from a lower frame.
    ///
    /// The passed FrameLayout will be updated.
    ///
    /// It is not an error to define a name that already exists in the topmost environment frame.
    /// In this case, a new activation frame location will be allocated to the variable.
    pub fn define(&mut self, name: &str, af_info: &SharedFrameLayout, initialized: bool) -> usize {
        let index = af_info.borrow().slot_count;
        af_info.borrow_mut().slot_count += 1;
        self.define_explicit(name, af_info.borrow().altitude, index, initialized)
    }

    /// Define a value on the global environment (bottommost frame).
    pub fn define_toplevel(&mut self, name: &str, af_info: &SharedFrameLayout) -> usize {
        if let Some(ref e) = self.parent {
            e.borrow_mut().define_toplevel(name, af_info)
        } else {
            let toplevel_afi = get_toplevel_afi(af_info);
            self.define(name, &toplevel_afi, false)
        }
    }

    /// Define a variable if it is not already present. Used for top-level defines.
    ///
    /// Returns the index of the variable in either case.
    pub fn define_if_absent(
        &mut self,
        name: &str,
        af_info: &SharedFrameLayout,
        initialized: bool,
    ) -> usize {
        match self.get(name) {
            Some(Binding::Variable(v)) => v.index,
            _ => self.define(name, af_info, initialized),
        }
    }

    /// Define a variable pointing to a specific index in the frame.
    pub fn define_explicit(
        &mut self,
        name: &str,
        altitude: usize,
        index: usize,
        initialized: bool,
    ) -> usize {
        self.variable_names
            .insert((altitude, index), name.to_string());
        self.bindings.insert(
            name.to_string(),
            Some(Binding::Variable(VariableBinding {
                altitude,
                index,
                initialized,
            })),
        );
        index
    }

    /// Define a macro in the current environment (topmost frame).
    ///
    /// It is legal to call [define_macro] with a name that is already used by a macro. In this
    /// case, the macro will be replaced.
    ///
    /// TODO: definition environment should be a weak ref to avoid cycles?
    pub fn define_macro(&mut self, name: &str, lambda: RootPtr, definition_environment: RcEnv) {
        self.bindings.insert(
            name.to_string(),
            Some(Binding::Macro(Macro {
                lambda,
                definition_environment,
            })),
        );
    }

    pub fn get(&self, name: &str) -> Option<Binding> {
        if self.bindings.contains_key(name) {
            self.bindings.get(name).and_then(Clone::clone)
        } else if let Some(ref e) = self.parent {
            e.borrow().get(name)
        } else {
            None
        }
    }

    pub fn get_name(&self, altitude: usize, index: usize) -> String {
        if let Some(s) = self.variable_names.get(&(altitude, index)) {
            s.clone()
        } else if let Some(ref e) = self.parent {
            e.borrow().get_name(altitude, index)
        } else {
            format!("unnamed variable {}/{}", altitude, index)
        }
    }

    pub fn parent(&self) -> Option<&RcEnv> {
        (&self.parent).as_ref()
    }

    pub fn mark_initialized(&mut self, name: &str) {
        match self.bindings.get_mut(name) {
            Some(Some(Binding::Variable(v))) => v.initialized = true,
            Some(_) => panic!("Tried to mark non-variable as initialized"),
            None => match self.parent {
                Some(ref e) => e.borrow_mut().mark_initialized(name),
                None => panic!(
                    "Tried to mark nonexistent variable `{}` as initialized",
                    name
                ),
            },
        }
    }

    /// Removes all variables whose names starts with `%` from the environment. This is called
    /// once the standard library has been loaded so normal code doesn't see the underlying
    /// primitives.
    pub fn remove_special(&mut self) {
        self.bindings.retain(|k, _v| !k.starts_with('%'));
    }
}

pub type RcEnv = Rc<RefCell<BindingEnvironment>>;

pub fn combine_syntactic_environments(
    closed_env: &RcEnv,
    free_env: &RcEnv,
    free_vars: &[String],
) -> Result<RcEnv, String> {
    // TODO: there are some conditions under which syntactic closures may point to nonexistent
    //       locations, because they have been popped off. We should take care of that somehow.

    let mut filtered = BindingEnvironment::new(Some(closed_env.clone()));
    for free_var in free_vars.iter() {
        let var = free_env.borrow().get(free_var);
        filtered.bindings.insert(free_var.clone(), var.clone());
        if let Some(Binding::Variable(v)) = var {
            filtered
                .variable_names
                .insert((v.altitude, v.index), free_var.clone());
        }
    }

    Ok(Rc::new(RefCell::new(filtered)))
}

// TODO make these fields private and have proper accessors
#[derive(Debug, PartialEq, Clone)]
pub struct ActivationFrame {
    pub parent: Option<PoolPtr>,
    pub values: Vec<PoolPtr>,
}

impl ActivationFrame {
    pub fn get_parent<'a>(&self) -> Option<&'a RefCell<Self>> {
        self.parent.map(|p| p.long_lived().get_activation_frame())
    }

    pub fn get(&self, arena: &Arena, depth: usize, index: usize) -> PoolPtr {
        if depth == 0 {
            self.values[index]
        } else if let Some(p) = self.get_parent() {
            p.borrow().get(arena, depth - 1, index)
        } else {
            panic!("Accessing depth with no parent.")
        }
    }

    pub fn depth(&self) -> usize {
        if let Some(p) = self.get_parent() {
            p.borrow().depth() + 1
        } else {
            0
        }
    }

    /// Guarantees that subsequent gets to `index`, or any lower index, on the toplevel
    /// environment, will be in bounds.
    ///
    /// Can only be called on the toplevel environment itself.
    pub fn ensure_index(&mut self, arena: &Arena, index: usize) {
        if self.parent.is_some() {
            panic!("ActivationFrame::ensure_size() called on non-root activation frame.");
        }
        if index >= self.values.len() {
            self.values.resize(index + 1, arena.undefined)
        }
    }

    pub fn set(&mut self, arena: &Arena, depth: usize, index: usize, value: PoolPtr) {
        if depth == 0 {
            self.values[index] = value;
        } else if let Some(p) = self.get_parent() {
            p.borrow_mut().set(arena, depth - 1, index, value);
        } else {
            panic!("Accessing depth with no parent.");
        }
    }
}

/// Compile-time information about an activation frame.
#[derive(Debug)]
pub struct FrameLayout {
    pub parent: Option<Rc<RefCell<FrameLayout>>>,
    pub altitude: usize,
    pub slot_count: usize,
}

pub type SharedFrameLayout = Rc<RefCell<FrameLayout>>;

impl FrameLayout {
    pub fn add_entry(&mut self) -> usize {
        let entry_index = self.slot_count;
        self.slot_count += 1;
        entry_index
    }
}

impl Default for FrameLayout {
    fn default() -> Self {
        FrameLayout {
            parent: None,
            altitude: 0,
            slot_count: 0,
        }
    }
}

pub fn extend_af_info(af_info: &SharedFrameLayout) -> SharedFrameLayout {
    let new_af_info = FrameLayout {
        parent: Some(af_info.clone()),
        altitude: af_info.borrow().altitude + 1,
        slot_count: 0,
    };
    Rc::new(RefCell::new(new_af_info))
}

pub fn get_toplevel_afi(af_info: &SharedFrameLayout) -> SharedFrameLayout {
    let borrowed_afi = af_info.borrow();
    if let Some(ref p) = borrowed_afi.parent.clone() {
        get_toplevel_afi(p)
    } else {
        af_info.clone()
    }
}
