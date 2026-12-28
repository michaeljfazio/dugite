//! CEK continuation stack.

use crate::machine::env::Env;
use crate::machine::value::{Args, Value};
use crate::term::Term;
use std::rc::Rc;

#[derive(Debug, Clone)]
pub enum Frame {
    AwaitArg {
        function: Value,
        env: Env,
    },
    AwaitFunTerm {
        argument: Rc<Term>,
        env: Env,
    },
    Force,
    /// The current value is applied to `args[next..]`, one after the other.
    /// Used by `case`, for the fields of the scrutinee. The arguments stay
    /// shared with the scrutinee: Haskell keeps their spine in one frame
    /// (`FrameAwaitFunValueN` / `FrameAwaitFunConN`, plutus-core
    /// `Cek/Internal.hs`). `next` is within `args`.
    ApplyArgs {
        args: Args,
        next: usize,
    },
    /// The fields of the `constr` term `term` are being evaluated from left to
    /// right; `evaluated` holds the finished ones, so the next one is
    /// `args[evaluated.len()]`. The term is shared, not copied.
    Constr {
        term: Rc<Term>,
        evaluated: Vec<Value>,
        env: Env,
    },
    /// The scrutinee of the `case` term `term` is being evaluated. The term is
    /// shared, not copied.
    Cases {
        term: Rc<Term>,
        env: Env,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Kont {
    frames: Vec<Frame>,
}

impl Kont {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, f: Frame) {
        self.frames.push(f);
    }

    pub fn pop(&mut self) -> Option<Frame> {
        self.frames.pop()
    }

    pub fn depth(&self) -> usize {
        self.frames.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Constant;
    use num_bigint::BigInt;

    fn int_val(n: i64) -> Value {
        Value::Const(Constant::Integer(BigInt::from(n)))
    }

    #[test]
    fn push_pop_lifo() {
        let mut k = Kont::new();
        k.push(Frame::Force);
        k.push(Frame::AwaitArg {
            function: int_val(1),
            env: Env::new(),
        });
        assert_eq!(k.depth(), 2);
        assert!(matches!(k.pop(), Some(Frame::AwaitArg { .. })));
        assert!(matches!(k.pop(), Some(Frame::Force)));
        assert!(k.pop().is_none());
    }

    #[test]
    fn push_beyond_former_hard_cap_succeeds() {
        // The CEK continuation stack is a heap-allocated `Vec<Frame>`
        // (no OS call-stack recursion), so depth is bounded only by
        // `ExBudget` exhaustion, exactly as in Haskell's `Context`
        // (`UntypedPlutusCore.Evaluation.Machine.Cek.Internal`), which
        // has no depth field at all. Pushing well past the former
        // 4096-frame cap must succeed (see #817).
        let mut k = Kont::new();
        for _ in 0..(4 * 1024 + 1000) {
            k.push(Frame::Force);
        }
        assert_eq!(k.depth(), 4 * 1024 + 1000);
    }
}
