use std::collections::{HashMap, HashSet};

use bytecode::{
    BoundLabel, CallableKind, ConstIdx, Constant, Feedback, FnBuilder, Function, FunctionId,
    FunctionMeta, GlobalDeclarations, JumpTarget, Label, Program, Reg, RegList, RestartMeta, RtArg,
    ScopeLayout, ScopeLocal, SourceEntryKind, SourceInfo, SourceMode, SourceSpan, TempScope,
    TestTypeKind,
};
use kette_syntax::ast::{
    AssignExpr, AstNode, AtomLiteral, BinaryExpr, BitString, CallExpr, Expr, ForExpr, GetExpr,
    IfExpr, IndexExpr, LetStmt, MatchArm, MatchExpr, Object, ObjectEntry, Pattern, PatternType,
    PatternValue, ReceiveExpr, RestartArm, RestartGuard, RestartReport, SendExpr, SignalExpr, Slot,
    SlotEntry, SlotKind, Stmt, TryArm, TryExpr, UnaryExpr, UseStmt, WhileExpr,
};
use kette_syntax::ops::{AssignOp, BinaryOp};
use kette_syntax::resolve::{BindingId, BindingKind, Resolution, Resolved, ScopeId};
use kette_syntax::{AstChildren, NodeId, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, Tree};
use vm_core::{BindingMode, INFO_GLOBAL, NativeIndex, ScopeFlags, Smi};

use crate::bit_program::{Segment, SegmentFlags, SegmentKind, SizeForm};
use crate::plan::{Frame, FrameId, FrameKind, Location, Plan, is_inline_block};
use crate::{CompileError, HANDLER_TAG_ABORT, HANDLER_TAG_RETURN, KetteBuiltins, bit_program};

pub fn generate(
    tree: &Tree,
    resolved: &Resolved,
    mode: SourceMode,
    source_info: SourceInfo,
    builtins: KetteBuiltins,
) -> Result<Program, CompileError> {
    let _span = trace::info_span!("kette::lower").entered();
    let plan = Plan::build(tree, resolved);
    let mut program = Program::with_capacity(plan.frames.len());
    for frame in 0..plan.frames.len() {
        let frame = FrameId(frame as u32);
        let generator = FunctionGen::new(tree, resolved, &plan, frame, mode, source_info, builtins);
        let function = generator.generate()?;
        program.add_function(function);
    }
    debug_assert!(
        bytecode::validate(&program).is_ok(),
        "compiler produced invalid bytecode: {:?}",
        bytecode::validate(&program)
    );
    Ok(program)
}

fn pattern_name(pattern: Pattern<'_>) -> Option<Box<[u8]>> {
    let token = match pattern {
        Pattern::Name(name) => name.name()?,
        Pattern::Type(pattern) => return pattern_name(pattern.pattern()?),
        Pattern::Alias(pattern) => pattern.alias()?,
        _ => return None,
    };
    Some(token.text().as_bytes().to_vec().into_boxed_slice())
}

#[derive(Clone, Copy)]
struct LoopCtx {
    break_label: JumpTarget,
    continue_label: JumpTarget,
    result: Reg,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeferredExit {
    Return,
    Break(usize),
    Continue(usize),
}

struct FinallyFrame {
    finally_entry: JumpTarget,
    token_reg: Reg,
    value_reg: Reg,
    loop_depth: usize,
    deferred: Vec<DeferredExit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TailMode {
    None,
    Guard,
    Loop,
}

#[derive(Clone, Copy)]
enum Place {
    Atom(NodeId),
    Named { receiver: Reg, name: ConstIdx },
    Indexed { receiver: Reg, key: Reg },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MatchAccess {
    Root(u32),
    Slot(ConstIdx),
    Index(usize),
    ArraySource,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MatchOccurrence {
    base: Option<u32>,
    access: MatchAccess,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MatchLiteral {
    Smi(i64),
    Float(u64),
    String(ConstIdx),
    Atom(ConstIdx),
    True,
    False,
    Null,
    Undefined,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MatchTestKind {
    IsObject,
    IsTuple,
    ArraySource,
    LengthEq(usize),
    LengthAtLeast(usize),
    OwnSlotCountEq(usize),
    Present,
    PresentProperty,
    Literal(MatchLiteral),
    UserType(u32),
    Value(u32),
    BitMatch(ConstIdx, u32),
}

struct MatchValue {
    base: NodeId,
    names: Vec<ConstIdx>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MatchTest {
    occurrence: u32,
    kind: MatchTestKind,
}

#[derive(Clone, Copy)]
enum MatchLeaf<'a> {
    Match(MatchArm<'a>),
    TrySignal(TryArm<'a>),
    TryCatchLive(i32),
    Jump(JumpTarget),
}

#[derive(Clone)]
struct MatchPlan<'a> {
    demands: Vec<u32>,
    bindings: Vec<(BindingId, u32)>,
    bit_bindings: Vec<(BindingId, u32, u32)>,
    rests: Vec<(BindingId, u32, usize)>,
    guard: Option<Expr<'a>>,
    leaf: MatchLeaf<'a>,
    group: usize,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MatchState {
    facts: Vec<(u32, bool)>,
    remaining: Vec<usize>,
}

#[derive(Clone, Copy)]
enum MatchNode<'a> {
    Fail,
    Test {
        test: u32,
        yes: u32,
        no: u32,
    },
    Switch {
        occurrence: u32,
        switch: u32,
        default: u32,
    },
    AtomSwitch {
        occurrence: u32,
        switch: u32,
        default: u32,
    },
    Guard {
        plan: usize,
        expr: Expr<'a>,
        pass: u32,
        fail: u32,
    },
    Leaf {
        plan: usize,
        bound: bool,
        next: Option<u32>,
    },
}

enum NodeLabel {
    Unbound(Label),
    Bound(BoundLabel),
}

impl NodeLabel {
    fn target(&self) -> JumpTarget {
        match self {
            Self::Unbound(label) => label.target(),
            Self::Bound(label) => (*label).into(),
        }
    }
}

struct MatchBuild<'a, 'f> {
    function: TempScope<'f, FunctionGen<'a>>,
    hole: Reg,
    plans: Vec<MatchPlan<'a>>,
    fail_message: ConstIdx,
    fail_target: Option<JumpTarget>,
    before_arm: Option<NativeIndex>,
    result: Option<Reg>,
    tail: bool,
    use_selection: bool,
    ignore_unbound: bool,
    end: JumpTarget,
    occurrences: Vec<MatchOccurrence>,
    occurrence_ids: HashMap<MatchOccurrence, u32>,
    occurrence_regs: Vec<Reg>,
    subjects: usize,
    tests: Vec<MatchTest>,
    test_ids: HashMap<MatchTest, u32>,
    capture_regs: Vec<Reg>,
    bit_args: Vec<Vec<Reg>>,
    values: Vec<MatchValue>,
    value_ids: HashMap<Vec<ConstIdx>, u32>,
    user_types: Vec<NodeId>,
    user_type_ids: HashMap<(Option<Resolution>, ConstIdx), u32>,
    nodes: Vec<MatchNode<'a>>,
    switches: Vec<Vec<(i64, u32)>>,
    atom_switches: Vec<Vec<(Box<[u8]>, u32)>>,
    next_group: usize,
    memo: HashMap<MatchState, u32>,
    labels: Vec<Option<NodeLabel>>,
    emitted: Vec<bool>,
}

struct FunctionGen<'a> {
    tree: &'a Tree,
    resolved: &'a Resolved,
    plan: &'a Plan,
    frame_id: FrameId,
    frame: &'a Frame,
    mode: SourceMode,
    source_info: SourceInfo,
    builtins: KetteBuiltins,
    b: FnBuilder,
    ctx_save: Reg,
    completion: Reg,
    loops: Vec<LoopCtx>,
    finalizers: Vec<FinallyFrame>,
    binding_overrides: HashMap<BindingId, Reg>,
    try_depth: u32,
    loop_label: Option<BoundLabel>,
}

impl AsMut<FnBuilder> for FunctionGen<'_> {
    fn as_mut(&mut self) -> &mut FnBuilder {
        &mut self.b
    }
}

impl<'a> AsMut<FunctionGen<'a>> for FunctionGen<'a> {
    fn as_mut(&mut self) -> &mut FunctionGen<'a> {
        self
    }
}

impl<'a> AsMut<FunctionGen<'a>> for TempScope<'_, FunctionGen<'a>> {
    fn as_mut(&mut self) -> &mut FunctionGen<'a> {
        self
    }
}

impl<'a> FunctionGen<'a> {
    fn new(
        tree: &'a Tree,
        resolved: &'a Resolved,
        plan: &'a Plan,
        frame_id: FrameId,
        mode: SourceMode,
        source_info: SourceInfo,
        builtins: KetteBuiltins,
    ) -> Self {
        let frame = plan.frame(frame_id);
        let arity = match frame.kind {
            FrameKind::Script => 0,
            FrameKind::Object(_) => frame.params.len() as u32,
            FrameKind::TryHandler(_) | FrameKind::ExprThunk(_) => 1,
        };
        let ctx_save = Reg::new(frame.local_count as i32);
        let completion = Reg::new(frame.local_count as i32 + 1);
        let mut b = FnBuilder::new(arity);
        b.set_temp_base(frame.local_count + 2);
        Self {
            tree,
            resolved,
            plan,
            frame_id,
            frame,
            mode,
            source_info,
            builtins,
            b,
            ctx_save,
            completion,
            loops: Vec::new(),
            finalizers: Vec::new(),
            binding_overrides: HashMap::new(),
            try_depth: 0,
            loop_label: None,
        }
    }

    fn finish(self) -> Function {
        let tail_callable = self.tail_callable();
        let span = self.span();
        let name = self.inferred_name();
        let mut function = self
            .b
            .finish(FunctionMeta {
                name,
                kind: CallableKind::Method,
                length: self.frame.params.len() as u32,
                strict: true,
                needs_bind_this: false,
                span,
            })
            .expect("kette function builder invariants");
        function.tail_callable = tail_callable;
        function
    }

    /// A function literal takes its name from the binding or slot it is
    /// directly assigned to.
    fn inferred_name(&self) -> Option<Box<[u8]>> {
        let FrameKind::Object(node) = self.frame.kind else {
            return None;
        };
        let mut syntax = SyntaxNode::new(self.tree, node);
        let mut parent = syntax.parent()?;
        while parent.kind() == SyntaxKind::Paren {
            syntax = parent;
            parent = syntax.parent()?;
        }
        match parent.kind() {
            SyntaxKind::LetStmt => {
                let statement = LetStmt::cast(parent)?;
                let pattern = statement.pattern()?;
                pattern_name(pattern)
            }
            SyntaxKind::Slot => {
                let slot = Slot::cast(parent)?;
                if slot.value()?.syntax().id() != syntax.id() {
                    return None;
                }
                slot.key_text()
                    .map(|name| name.as_bytes().to_vec().into_boxed_slice())
            }
            SyntaxKind::AssignExpr => {
                let assignment = AssignExpr::cast(parent)?;
                if assignment.value()?.syntax().id() != syntax.id() {
                    return None;
                }
                match assignment.place()? {
                    Expr::Get(get) => get
                        .name()
                        .map(|name| name.text().as_bytes().to_vec().into_boxed_slice()),
                    Expr::Atom(atom) => atom
                        .token()
                        .map(|name| name.text().as_bytes().to_vec().into_boxed_slice()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn span(&self) -> SourceSpan {
        let range = match self.frame.kind {
            FrameKind::Script => self.tree.node(self.tree.root_id()).range,
            FrameKind::Object(node) | FrameKind::TryHandler(node) | FrameKind::ExprThunk(node) => {
                self.tree.node(node).range
            }
        };
        SourceSpan::new(range.start, range.end)
    }

    fn with_loop<T: AsMut<Self>, R>(
        g: &mut T,
        ctx: LoopCtx,
        f: impl FnOnce(&mut T) -> Result<R, CompileError>,
    ) -> Result<R, CompileError> {
        g.as_mut().loops.push(ctx);
        let res = f(g);
        g.as_mut().loops.pop();
        res
    }

    fn with_source<T: AsMut<Self>>(
        g: &mut T,
        span: TextRange,
        f: impl FnOnce(&mut T) -> Result<SourceEntryKind, CompileError>,
    ) -> Result<(), CompileError> {
        let start = {
            let fg = g.as_mut();
            (fg.source_info == SourceInfo::Complete).then(|| fg.b.source_position())
        };
        let kind = f(g)?;
        if let Some(start) = start {
            g.as_mut()
                .b
                .record_source_at(start, SourceSpan::new(span.start, span.end), kind);
        }
        Ok(())
    }

    fn err_node<T>(&self, node: NodeId, message: impl Into<String>) -> Result<T, CompileError> {
        Err(CompileError {
            range: self.tree.node(node).range,
            message: message.into(),
        })
    }

    fn binding(&self, token: SyntaxToken<'a>) -> Result<BindingId, CompileError> {
        self.resolved
            .binding_of_token(token.id())
            .ok_or_else(|| CompileError {
                range: token.text_range(),
                message: format!("unbound declaration `{}`", token.text()),
            })
    }

    fn load_binding(&mut self, binding: BindingId) -> Result<(), CompileError> {
        if let Some(&reg) = self.binding_overrides.get(&binding) {
            self.b.load(reg);
            return Ok(());
        }
        let info = self.resolved.binding(binding);
        match self.plan.location(binding) {
            Location::Reg(reg) => {
                if self.plan.binding_frame(binding) != self.frame_id {
                    let name = self.resolved.name(info.name).to_string();
                    return self.err_node(
                        self.tree.root_id(),
                        format!(
                            "register upvar `{name}` binding_frame={:?} use_frame={:?}",
                            self.plan.binding_frame(binding),
                            self.frame_id
                        ),
                    );
                }
                self.b.load(reg);
            }
            Location::Context(slot) => {
                let depth = self
                    .plan
                    .context_depth(self.frame_id, self.plan.binding_frame(binding));
                self.b.load_context_slot(slot, depth);
            }
        }
        Ok(())
    }

    fn store_binding(&mut self, binding: BindingId) -> Result<(), CompileError> {
        if let Some(&reg) = self.binding_overrides.get(&binding) {
            self.b.store(reg);
            return Ok(());
        }
        let info = self.resolved.binding(binding);
        match self.plan.location(binding) {
            Location::Reg(reg) => {
                if self.plan.binding_frame(binding) != self.frame_id {
                    let name = self.resolved.name(info.name).to_string();
                    return self.err_node(
                        self.tree.root_id(),
                        format!(
                            "register upvar `{name}` binding_frame={:?} use_frame={:?}",
                            self.plan.binding_frame(binding),
                            self.frame_id
                        ),
                    );
                }
                self.b.store(reg);
            }
            Location::Context(slot) => {
                let depth = self
                    .plan
                    .context_depth(self.frame_id, self.plan.binding_frame(binding));
                self.b.store_context_slot(slot, depth);
            }
        }
        Ok(())
    }

    fn load_resolution(&mut self, node: NodeId) -> Result<(), CompileError> {
        match self.resolved.resolution(node) {
            Some(Resolution::Local(binding) | Resolution::Upvar(binding)) => {
                self.load_binding(binding)
            }
            Some(Resolution::Global) => {
                let name = self.node_name(node);
                self.load_global(&name);
                Ok(())
            }
            None => self.err_node(node, "identifier resolution"),
        }
    }

    fn store_resolution(&mut self, node: NodeId) -> Result<(), CompileError> {
        match self.resolved.resolution(node) {
            Some(Resolution::Local(binding) | Resolution::Upvar(binding)) => {
                self.store_binding(binding)
            }
            Some(Resolution::Global) => {
                let name = self.node_name(node);
                let name = self.b.name(name.as_bytes());
                let feedback = self.b.new_feedback();
                self.b.store_global(name, feedback);
                Ok(())
            }
            None => self.err_node(node, "identifier resolution"),
        }
    }

    fn node_name(&self, node: NodeId) -> String {
        let syntax = SyntaxNode::new(self.tree, node);
        syntax
            .first_token()
            .map(|token| token.text().to_string())
            .unwrap_or_default()
    }

    fn load_global(&mut self, name: &str) {
        let name = self.b.name(name.as_bytes());
        let feedback = self.b.new_feedback();
        self.b.load_global(name, feedback);
    }

    fn generate(mut self) -> Result<Function, CompileError> {
        self.prologue()?;
        if self.tail_callable() {
            self.loop_label = Some(self.b.bind_here());
        }
        match self.frame.kind {
            FrameKind::Script => {
                let script = self.tree.script();
                self.statements(script.statements(), self.completion)?;
            }
            FrameKind::Object(node) => {
                let object = Object::cast(SyntaxNode::new(self.tree, node))
                    .expect("object frame points at an Object");
                let tail = self.tail_callable();
                self.object_body(object, self.completion, tail)?;
            }
            FrameKind::TryHandler(node) => {
                let expr = TryExpr::cast(SyntaxNode::new(self.tree, node))
                    .expect("try handler frame points at a TryExpr");
                self.emit_try_handler_frame(expr)?;
            }
            FrameKind::ExprThunk(node) => {
                let syntax = SyntaxNode::new(self.tree, node);
                let expr = RestartGuard::cast(syntax)
                    .and_then(RestartGuard::condition)
                    .or_else(|| RestartReport::cast(syntax).and_then(RestartReport::value));
                if let Some(expr) = expr {
                    self.expr(expr)?;
                    if self.b.is_live() {
                        self.b.store(self.completion);
                    }
                }
            }
        }
        self.b.load(self.completion);
        self.emit_return();
        Ok(self.finish())
    }

    fn emit_return(&mut self) {
        if !self.b.is_live() {
            return;
        }
        if self.frame.creates_context {
            self.b.pop_context(self.ctx_save);
        }
        self.b.ret();
    }

    fn prologue(&mut self) -> Result<(), CompileError> {
        let root_global = matches!(self.frame.kind, FrameKind::Script)
            && matches!(self.mode, SourceMode::Script | SourceMode::Repl);
        if self.frame.creates_context {
            let mut locals = Vec::new();
            for &scope in &self.frame.scopes {
                for &binding_id in &self.resolved.scope(scope).bindings {
                    let binding = self.resolved.binding(binding_id);
                    let is_param =
                        matches!(binding.kind, BindingKind::Param | BindingKind::SelfParam)
                            || self.frame.rest == Some(binding_id);
                    let mut info = if is_param {
                        BindingMode::Var as i64
                    } else {
                        BindingMode::Let as i64
                    };
                    if root_global && !is_param {
                        info |= INFO_GLOBAL;
                    }
                    locals.push(ScopeLocal {
                        name: self.resolved.name(binding.name).as_bytes().into(),
                        info: info as u32,
                    });
                }
            }
            let mut flags = ScopeFlags::DECLARATION;
            if root_global {
                flags |= ScopeFlags::SCRIPT;
                if self.mode == SourceMode::Repl {
                    flags |= ScopeFlags::REPL;
                }
            } else if matches!(self.frame.kind, FrameKind::Script) {
                flags |= ScopeFlags::MODULE;
            }
            let info = self.b.constant(Constant::ScopeInfo(ScopeLayout {
                locals: locals.into_boxed_slice(),
                flags: flags.bits(),
            }));
            self.b.create_function_context(info);
            self.b.push_context(self.ctx_save);
        }
        if root_global {
            let declarations = GlobalDeclarations {
                vars: Box::new([]),
                funcs: Box::new([]),
            };
            let index = self.b.constant(Constant::GlobalDeclarations(declarations));
            self.b
                .call_native_staged(self.builtins.declare_globals, &[RtArg::Const(index)]);
        }
        self.b.load_undefined();
        self.b.store(self.completion);

        for (index, &binding) in self.frame.params.iter().enumerate() {
            let param = self.b.param(index as u32);
            match self.plan.location(binding) {
                Location::Reg(reg) => self.b.move_reg(reg, param),
                Location::Context(slot) => {
                    self.b.load(param);
                    self.b.store_context_slot(slot, 0);
                }
            }
        }
        if let Some(rest) = self.frame.rest {
            self.b.create_rest_parameter(self.frame.params.len() as u32);
            self.store_binding(rest)?;
        }
        if let Some(this) = self.frame.self_binding {
            self.b.load(self.b.this_reg());
            self.store_binding(this)?;
        }
        Ok(())
    }

    fn statements(
        &mut self,
        statements: AstChildren<'a, Stmt<'a>>,
        sink: Reg,
    ) -> Result<(), CompileError> {
        for statement in statements {
            if !self.b.is_live() {
                break;
            }
            self.statement(statement, sink)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: Stmt<'a>, sink: Reg) -> Result<(), CompileError> {
        let span = statement.syntax().text_range();
        Self::with_source(self, span, |g| {
            match statement {
                Stmt::Let(statement) => g.let_statement(statement)?,
                Stmt::Use(statement) => g.use_statement(statement)?,
                Stmt::Expr(statement) => {
                    if let Some(expr) = statement.expr() {
                        g.expr(expr)?;
                        if g.b.is_live() {
                            g.b.store(sink);
                        }
                    }
                }
            }
            Ok(SourceEntryKind::Stmt)
        })
    }

    fn object_body(
        &mut self,
        object: Object<'a>,
        sink: Reg,
        tail: bool,
    ) -> Result<(), CompileError> {
        let entries: Vec<_> = object.entries().collect();
        let last = entries.len().saturating_sub(1);
        for (index, entry) in entries.into_iter().enumerate() {
            if !self.b.is_live() {
                break;
            }
            match entry {
                ObjectEntry::Slot(_) | ObjectEntry::Params(_) => {}
                ObjectEntry::Let(statement) => self.let_statement(statement)?,
                ObjectEntry::Use(statement) => self.use_statement(statement)?,
                ObjectEntry::Expr(statement) => {
                    if let Some(expr) = statement.expr() {
                        let mut tailed = false;
                        if tail && index == last && self.try_depth == 0 {
                            tailed = self.tail_expr(expr)?;
                        }
                        if !tailed {
                            self.expr(expr)?;
                        }
                        if self.b.is_live() {
                            self.b.store(sink);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn tail_callable(&self) -> bool {
        matches!(self.frame.kind, FrameKind::Object(_))
            && !self.frame.creates_context
            && self.frame.context_slots == 0
            && self.frame.rest.is_none()
    }

    fn tail_expr(&mut self, expr: Expr<'a>) -> Result<bool, CompileError> {
        match expr {
            Expr::Call(call) => {
                self.call_expr(call, true)?;
                Ok(true)
            }
            Expr::Send(send) => {
                self.send_expr(send, true)?;
                Ok(true)
            }
            Expr::If(expr) => {
                self.if_expr(expr, true)?;
                Ok(true)
            }
            Expr::Match(expr) => {
                self.match_expr(expr, None, true)?;
                Ok(true)
            }
            Expr::Receive(expr) => {
                self.receive_expr(expr, true)?;
                Ok(true)
            }
            Expr::Paren(paren) => {
                let Some(inner) = paren.expr() else {
                    return Ok(false);
                };
                self.tail_expr(inner)
            }
            _ => Ok(false),
        }
    }

    fn tail_mode_call(&self, callee: Option<Expr<'a>>, argc: usize) -> TailMode {
        if argc != self.frame.params.len() {
            return TailMode::None;
        }
        match callee {
            Some(Expr::Atom(atom)) => {
                let Some(token) = atom.token() else {
                    return TailMode::None;
                };
                if token.kind() == SyntaxKind::SelfContext {
                    return TailMode::Loop;
                }
                let Some(resolution) = self.resolved.resolution(atom.syntax().id()) else {
                    return TailMode::None;
                };
                let binding = match resolution {
                    Resolution::Local(binding) | Resolution::Upvar(binding) => binding,
                    Resolution::Global => return TailMode::None,
                };
                if self.frame.recursive_binding != Some(binding) {
                    return TailMode::None;
                }
                let binding = self.resolved.binding(binding);
                if binding.assigned || binding.in_loop {
                    TailMode::Guard
                } else {
                    TailMode::Loop
                }
            }
            Some(Expr::Paren(paren)) => paren.expr().map_or(TailMode::None, |inner| {
                self.tail_mode_call(Some(inner), argc)
            }),
            _ => TailMode::None,
        }
    }

    fn tail_mode_send(&self, receiver: Option<Expr<'a>>, argc: usize) -> TailMode {
        if argc != self.frame.params.len() {
            return TailMode::None;
        }
        match receiver {
            Some(Expr::Atom(atom))
                if atom
                    .token()
                    .is_some_and(|token| token.kind() == SyntaxKind::SelfKw) =>
            {
                TailMode::Guard
            }
            Some(Expr::Paren(paren)) => paren.expr().map_or(TailMode::None, |inner| {
                self.tail_mode_send(Some(inner), argc)
            }),
            _ => TailMode::None,
        }
    }

    fn let_statement(&mut self, statement: LetStmt<'a>) -> Result<(), CompileError> {
        if let Some(value) = statement.value() {
            self.expr(value)?;
        }
        if self.b.is_live()
            && let Some(pattern) = statement.pattern()
        {
            self.bind_pattern_acc(pattern)?;
        }
        Ok(())
    }

    fn use_statement(&mut self, statement: UseStmt<'a>) -> Result<(), CompileError> {
        let Some(value) = statement.value() else {
            return self.err_node(statement.syntax().id(), "`use` statement without a source");
        };
        let mut g = TempScope::new(self);
        let source = g.temp();
        g.expr(value)?;
        if !g.b.is_live() {
            return Ok(());
        }
        g.b.store(source);
        if let Some(Resolution::Local(binding) | Resolution::Upvar(binding)) =
            g.resolved.resolution(statement.syntax().id())
        {
            g.b.load(source);
            g.store_binding(binding)?;
        }
        if let Some(selection) = statement.selection() {
            g.bind_pattern_with(
                Pattern::Object(selection),
                source,
                true,
                false,
                b"`use` selection did not match value",
            )?;
        } else if g.resolved.resolution(statement.syntax().id()).is_none() {
            return g.err_node(
                statement.syntax().id(),
                "cannot infer a name for `use`; add `as name`",
            );
        }
        Ok(())
    }

    fn inline_body(
        &mut self,
        object: Object<'a>,
        sink: Reg,
        tail: bool,
    ) -> Result<(), CompileError> {
        if object.params().is_some() {
            return self.err_node(
                object.syntax().id(),
                "parameters in an inlined control body",
            );
        }
        if object.has_slots() {
            return self.err_node(object.syntax().id(), "slots in a control body");
        }
        self.object_body(object, sink, tail)
    }

    fn emit_branch_body(
        &mut self,
        body: Expr<'a>,
        result: Reg,
        tail: bool,
        always_inline_object: bool,
    ) -> Result<(), CompileError> {
        match body {
            Expr::Object(object) if always_inline_object || is_inline_block(object) => {
                self.inline_body(object, result, tail)?;
            }
            other => {
                let mut tailed = false;
                if tail {
                    tailed = self.tail_expr(other)?;
                }
                if !tailed {
                    self.expr(other)?;
                }
                if self.b.is_live() {
                    self.b.store(result);
                }
            }
        }
        Ok(())
    }

    fn expr(&mut self, expr: Expr<'a>) -> Result<(), CompileError> {
        match expr {
            Expr::Atom(atom) => self.atom(atom),
            Expr::AtomLiteral(atom) => {
                self.atom_literal(atom);
                Ok(())
            }
            Expr::Paren(paren) => {
                if let Some(expr) = paren.expr() {
                    self.expr(expr)?;
                }
                Ok(())
            }
            Expr::Object(object) => self.object(object),
            Expr::Array(array) => {
                let elements: Vec<_> = array.elements().collect();
                let mut g = TempScope::new(self);
                if elements.is_empty() {
                    g.b.create_empty_array_literal();
                } else {
                    g.b.create_sized_array_literal(elements.len() as u32);
                }
                let array = g.stage_acc();
                for (index, element) in elements.into_iter().enumerate() {
                    g.expr(element)?;
                    if !g.b.is_live() {
                        return Ok(());
                    }
                    let feedback = g.b.new_feedback();
                    g.b.store_in_array_literal(array, index as u32, feedback);
                }
                g.b.load(array);
                Ok(())
            }
            Expr::Tuple(tuple) => {
                let elements: Vec<_> = tuple.elements().collect();
                let mut g = TempScope::new(self);
                let mut args = Vec::with_capacity(elements.len());
                for element in elements {
                    g.expr(element)?;
                    if !g.b.is_live() {
                        return Ok(());
                    }
                    args.push(RtArg::Reg(g.stage_acc()));
                }
                let make_tuple = g.builtins.make_tuple;
                g.b.call_native_staged(make_tuple, &args);
                Ok(())
            }
            Expr::If(expr) => self.if_expr(expr, false),
            Expr::While(expr) => self.while_expr(expr),
            Expr::For(expr) => self.for_expr(expr),
            Expr::Try(expr) => self.try_expr(expr),
            Expr::Signal(expr) => self.signal_expr(expr),
            Expr::Return(statement) => {
                if matches!(self.frame.kind, FrameKind::TryHandler(_)) {
                    if let Some(value) = statement.value() {
                        self.expr(value)?;
                    } else {
                        self.b.load_null();
                    }
                    if self.b.is_live() {
                        self.emit_nonlocal_return_acc();
                    }
                    return Ok(());
                }
                let tail =
                    self.try_depth == 0 && self.finalizers.is_empty() && self.tail_callable();
                let mut tailed = false;
                if let Some(value) = statement.value() {
                    if tail {
                        tailed = self.tail_expr(value)?;
                    }
                    if !tailed {
                        self.expr(value)?;
                    }
                } else {
                    self.b.load_null();
                }
                if self.b.is_live() {
                    self.emit_return_acc();
                }
                Ok(())
            }
            Expr::Break(statement) => {
                let Some(loop_idx) = self.loops.len().checked_sub(1) else {
                    return self.err_node(statement.syntax().id(), "break outside a loop");
                };
                if let Some(value) = statement.value() {
                    self.expr(value)?;
                } else {
                    self.b.load_null();
                }
                if self.b.is_live() {
                    self.emit_loop_exit(loop_idx, true);
                }
                Ok(())
            }
            Expr::Continue(statement) => {
                let Some(loop_idx) = self.loops.len().checked_sub(1) else {
                    return self.err_node(statement.syntax().id(), "continue outside a loop");
                };
                self.emit_loop_exit(loop_idx, false);
                Ok(())
            }
            Expr::Unary(expr) => self.unary_expr(expr),
            Expr::Binary(expr) => self.binary_expr(expr),
            Expr::Assign(expr) => self.assign_expr(expr),
            Expr::Get(expr) => self.get_expr(expr),
            Expr::Index(expr) => self.index_expr(expr),
            Expr::Send(expr) => self.send_expr(expr, false),
            Expr::Call(expr) => self.call_expr(expr, false),
            Expr::Match(expr) => self.match_expr(expr, None, false),
            Expr::Receive(expr) => self.receive_expr(expr, false),
            Expr::BitString(bits) => self.bit_string_expr(bits),
        }
    }

    fn bit_string_expr(&mut self, bits: BitString<'a>) -> Result<(), CompileError> {
        enum BitArg<'a> {
            Expr(Expr<'a>),
            Bytes(ConstIdx),
        }
        let mut segments: Vec<Segment> = Vec::new();
        let mut args: Vec<BitArg<'a>> = Vec::new();
        let mut next_arg = 1u32;
        for segment in bits.segments() {
            let Some(value) = segment.value() else {
                return self.err_node(segment.syntax().id(), "missing bit segment value");
            };
            let type_tokens = segment.type_tokens();
            let (mut kind, signed, mut little, mut unit) =
                self.bit_type(segment.syntax().id(), type_tokens.clone())?;
            let string_literal = match value {
                Expr::Atom(atom) => atom
                    .token()
                    .filter(|token| token.kind() == SyntaxKind::String)
                    .map(|token| decode_string(token.text())),
                _ => None,
            };
            let mut string_literal = string_literal;
            if let Some(bytes) = string_literal.as_deref()
                && matches!(
                    kind,
                    SegmentKind::Utf8 | SegmentKind::Utf16 | SegmentKind::Utf32
                )
            {
                let Some(encoded) = encode_utf_string(bytes, kind, little) else {
                    return self.err_node(segment.syntax().id(), "string is not valid UTF-8");
                };
                string_literal = Some(encoded);
                kind = SegmentKind::Binary;
                unit = 8;
                little = false;
            }
            if string_literal.is_some() && type_tokens.is_empty() {
                kind = SegmentKind::Binary;
                unit = 8;
                little = false;
            }
            let mut descriptor = Segment {
                kind,
                flags: SegmentFlags::empty(),
                size_form: SizeForm::Default,
                size: 0,
                unit,
                literal: 0,
            };
            if signed {
                descriptor.flags |= SegmentFlags::SIGNED;
            }
            if little {
                descriptor.flags |= SegmentFlags::LITTLE;
            }
            match string_literal {
                Some(bytes) => {
                    if kind != SegmentKind::Binary && kind != SegmentKind::Bitstring {
                        return self
                            .err_node(segment.syntax().id(), "a string segment is binary data");
                    }
                    let bytes = self.b.constant(Constant::Bytes(bytes.into_boxed_slice()));
                    args.push(BitArg::Bytes(bytes));
                }
                None => args.push(BitArg::Expr(value)),
            }
            next_arg += 1;
            if let Some(size) = segment.size() {
                descriptor.size_form = SizeForm::Arg;
                descriptor.size = next_arg;
                args.push(BitArg::Expr(size));
                next_arg += 1;
            }
            segments.push(descriptor);
        }
        let program = self.b.constant(Constant::Bytes(
            bit_program::encode(&segments).into_boxed_slice(),
        ));
        let mut g = TempScope::new(self);
        g.b.load_constant(program);
        let mut regs = Vec::with_capacity(args.len() + 1);
        regs.push(g.stage_acc());
        for arg in args {
            match arg {
                BitArg::Expr(expr) => g.expr(expr)?,
                BitArg::Bytes(index) => g.b.load_constant(index),
            }
            regs.push(g.stage_acc());
        }
        Self::emit_global_send(&mut g, "BitArray", b"build", &regs);
        Ok(())
    }

    fn bit_type(
        &mut self,
        node: NodeId,
        tokens: Vec<SyntaxToken<'a>>,
    ) -> Result<(SegmentKind, bool, bool, u32), CompileError> {
        let mut kind = SegmentKind::Integer;
        let mut signed = false;
        let mut little = false;
        let mut unit = 1u32;
        let mut unit_explicit = false;
        let mut index = 0;
        while index < tokens.len() {
            let token = tokens[index];
            match token.kind() {
                SyntaxKind::Minus => {
                    index += 1;
                    continue;
                }
                SyntaxKind::Ident => {}
                _ => {
                    return self.err_node(node, "invalid bit type specifier");
                }
            }
            match token.text() {
                "integer" => kind = SegmentKind::Integer,
                "float" => kind = SegmentKind::Float,
                "binary" | "bytes" => {
                    kind = SegmentKind::Binary;
                    if !unit_explicit {
                        unit = 8;
                    }
                }
                "bitstring" | "bits" => {
                    kind = SegmentKind::Bitstring;
                    if !unit_explicit {
                        unit = 1;
                    }
                }
                "utf8" => kind = SegmentKind::Utf8,
                "utf16" => kind = SegmentKind::Utf16,
                "utf32" => kind = SegmentKind::Utf32,
                "signed" => signed = true,
                "unsigned" => signed = false,
                "big" => little = false,
                "little" => little = true,
                "native" => little = cfg!(target_endian = "little"),
                "unit" => {
                    index += 1;
                    if tokens.get(index).map(|token| token.kind()) != Some(SyntaxKind::Colon) {
                        return self.err_node(node, "expected `unit:<n>`");
                    }
                    index += 1;
                    let Some(value) = tokens.get(index) else {
                        return self.err_node(node, "expected a unit value");
                    };
                    let parsed = value.text().parse::<u32>().unwrap_or(0);
                    if parsed == 0 || parsed > 256 {
                        return self.err_node(node, "unit must be 1..256");
                    }
                    unit = parsed;
                    unit_explicit = true;
                }
                other => {
                    return self.err_node(node, format!("unknown bit type `{other}`"));
                }
            }
            index += 1;
        }
        if kind == SegmentKind::Bitstring && unit != 1 {
            return self.err_node(node, "bitstring segments only support unit 1");
        }
        if matches!(
            kind,
            SegmentKind::Float | SegmentKind::Utf8 | SegmentKind::Utf16 | SegmentKind::Utf32
        ) && unit != 1
        {
            return self.err_node(node, "this bit type only supports unit 1");
        }
        Ok((kind, signed, little, unit))
    }

    fn atom(&mut self, atom: kette_syntax::ast::Atom<'a>) -> Result<(), CompileError> {
        let Some(token) = atom.token() else {
            return self.err_node(atom.syntax().id(), "empty atom");
        };
        match token.kind() {
            SyntaxKind::Ident | SyntaxKind::SelfKw => self.load_resolution(atom.syntax().id()),
            SyntaxKind::SelfContext => {
                self.b.load_current_closure();
                Ok(())
            }
            SyntaxKind::True => {
                self.b.load_true();
                Ok(())
            }
            SyntaxKind::False => {
                self.b.load_false();
                Ok(())
            }
            SyntaxKind::Null => {
                self.b.load_null();
                Ok(())
            }
            SyntaxKind::Number => {
                let value = token.text().parse::<f64>().unwrap_or(0.0);
                self.number(value);
                Ok(())
            }
            SyntaxKind::String => {
                let bytes = decode_string(token.text());
                let index = self
                    .b
                    .constant(Constant::Utf8String(bytes.into_boxed_slice()));
                self.b.load_constant(index);
                Ok(())
            }
            SyntaxKind::Character => {
                let Some(value) = decode_char(token.text()) else {
                    return self.err_node(
                        atom.syntax().id(),
                        "character literal must contain exactly one Unicode scalar",
                    );
                };
                self.b.load_smi(value as i32);
                Ok(())
            }
            _ => self.err_node(atom.syntax().id(), "unsupported literal"),
        }
    }

    fn number(&mut self, value: f64) {
        const MAX_EXACT_INT: f64 = 9007199254740991.0;
        let is_int = value.fract() == 0.0 && !(value == 0.0 && value.is_sign_negative());
        if is_int && value.abs() <= MAX_EXACT_INT {
            self.b.load_i64(value as i64);
        } else {
            let index = self.b.constant(Constant::Float(value));
            self.b.load_constant(index);
        }
    }

    fn atom_literal(&mut self, atom: AtomLiteral<'a>) {
        let Some(token) = atom.name() else {
            return;
        };
        let name = match token.kind() {
            SyntaxKind::String => decode_string(token.text()),
            _ => token.text().as_bytes().to_vec(),
        };
        let index = self.b.constant(Constant::Atom(name.into_boxed_slice()));
        self.b.load_constant(index);
    }

    fn get_expr(&mut self, expr: GetExpr<'a>) -> Result<(), CompileError> {
        let Some(receiver) = expr.receiver() else {
            return self.err_node(expr.syntax().id(), "missing receiver");
        };
        let Some(name) = expr.name() else {
            return self.err_node(expr.syntax().id(), "missing property name");
        };
        let mut g = TempScope::new(self);
        g.expr(receiver)?;
        Self::with_source(&mut g, name.text_range(), |g| {
            let receiver = g.stage_acc();
            let name = g.b.name(name.text().as_bytes());
            let feedback = g.b.new_feedback();
            g.b.load_named_property(receiver, name, feedback);
            Ok(SourceEntryKind::Get {
                load: feedback.index(),
            })
        })
    }

    fn emit_index_key(&mut self, index: IndexExpr<'a>) -> Result<(), CompileError> {
        if let Some(number) = index.number() {
            let value = number.text().parse::<i32>().unwrap_or(0);
            self.b.load_smi(value);
            Ok(())
        } else if let Some(expr) = index.index() {
            self.expr(expr)
        } else {
            self.err_node(index.syntax().id(), "missing index")
        }
    }

    fn index_expr(&mut self, expr: IndexExpr<'a>) -> Result<(), CompileError> {
        let Some(receiver) = expr.receiver() else {
            return self.err_node(expr.syntax().id(), "missing receiver");
        };
        let mut g = TempScope::new(self);
        g.expr(receiver)?;
        let receiver = g.stage_acc();
        g.emit_index_key(expr)?;
        let feedback = g.b.new_feedback();
        g.b.load_indexed(receiver, feedback);
        Ok(())
    }

    fn send_expr(&mut self, expr: SendExpr<'a>, tail: bool) -> Result<(), CompileError> {
        let Some(receiver) = expr.receiver() else {
            return self.err_node(expr.syntax().id(), "missing receiver");
        };
        let Some(name) = expr.name() else {
            return self.err_node(expr.syntax().id(), "missing method name");
        };
        let Some(args) = expr.args() else {
            return self.err_node(expr.syntax().id(), "missing arguments");
        };
        let args = args.items();
        let has_spread = args.iter().any(|(spread, _)| *spread);
        let mode = if tail && !has_spread {
            self.tail_mode_send(Some(receiver), args.len())
        } else {
            TailMode::None
        };
        let mut g = TempScope::new(self);
        g.expr(receiver)?;
        Self::with_source(&mut g, name.text_range(), |g| {
            let receiver = g.stage_acc();
            let name = g.b.name(name.text().as_bytes());
            let feedback = g.b.new_feedback();
            g.b.load_named_property(receiver, name, feedback);
            let callee = g.stage_acc();
            let call = if mode == TailMode::Guard {
                Self::guarded_tail_args(g, callee, receiver, &args, false)?;
                u32::MAX
            } else {
                Self::call_args(g, callee, Some(receiver), None, &args)?
                    .map_or(u32::MAX, Feedback::index)
            };
            Ok(SourceEntryKind::Send {
                load: feedback.index(),
                call,
            })
        })
    }

    fn call_expr(&mut self, expr: CallExpr<'a>, tail: bool) -> Result<(), CompileError> {
        let Some(receiver) = expr.receiver() else {
            return self.err_node(expr.syntax().id(), "missing callee");
        };
        let Some(args) = expr.args() else {
            return self.err_node(expr.syntax().id(), "missing arguments");
        };
        let args = args.items();
        let has_spread = args.iter().any(|(spread, _)| *spread);
        // Direct `resume(v)` inside a `signal` handler compiles to a plain bytecode `Return`.
        if !has_spread
            && matches!(self.frame.kind, FrameKind::TryHandler(_))
            && args.len() <= 1
            && let Expr::Atom(atom) = receiver
            && atom
                .token()
                .is_some_and(|t| t.kind() == SyntaxKind::Ident && t.text() == "resume")
            && matches!(
                self.resolved.resolution(atom.syntax().id()),
                Some(Resolution::Global)
            )
        {
            if let Some(&(_, arg)) = args.first() {
                self.expr(arg)?;
            } else {
                self.b.load_null();
            }
            if self.b.is_live() {
                self.emit_return_acc();
            }
            return Ok(());
        }
        let mode = if tail && !has_spread {
            self.tail_mode_call(Some(receiver), args.len())
        } else {
            TailMode::None
        };
        let mut g = TempScope::new(self);
        let callee_range = receiver.syntax().text_range();
        if mode == TailMode::Loop {
            return Self::with_source(&mut g, callee_range, |g| {
                Self::tail_loop_args(g, &args, true)?;
                Ok(SourceEntryKind::Call { call: u32::MAX })
            });
        }
        g.expr(receiver)?;
        Self::with_source(&mut g, callee_range, |g| {
            let callee = g.stage_acc();
            let call = if mode == TailMode::Guard {
                Self::guarded_tail_args(g, callee, callee, &args, true)?;
                u32::MAX
            } else {
                Self::call_args(g, callee, None, None, &args)?.map_or(u32::MAX, Feedback::index)
            };
            Ok(SourceEntryKind::Call { call })
        })
    }

    fn call_args(
        g: &mut TempScope<'_, Self>,
        callee: Reg,
        receiver: Option<Reg>,
        prefix: Option<Reg>,
        args: &[(bool, Expr<'a>)],
    ) -> Result<Option<Feedback>, CompileError> {
        let recv = receiver.unwrap_or(callee);
        if args.iter().any(|(spread, _)| *spread) {
            let mut mask = Vec::with_capacity(args.len() + usize::from(prefix.is_some()));
            let mut rt_args = Vec::with_capacity(args.len() + 4);
            rt_args.push(RtArg::Reg(callee));
            rt_args.push(RtArg::Reg(recv));
            if let Some(p) = prefix {
                mask.push(b'0');
                rt_args.push(RtArg::Reg(p));
            }
            for &(spread, arg) in args {
                mask.push(if spread { b'1' } else { b'0' });
                g.expr(arg)?;
                rt_args.push(RtArg::Reg(g.stage_acc()));
            }
            let mask_const = g.b.constant(Constant::String(mask.into_boxed_slice()));
            g.b.load_constant(mask_const);
            let mask_reg = g.stage_acc();
            rt_args.insert(2, RtArg::Reg(mask_reg));
            let call_spread = g.builtins.call_spread;
            g.b.call_native_staged(call_spread, &rt_args);
            return Ok(None);
        }
        let total = args.len() + usize::from(prefix.is_some());
        let feedback = g.b.new_feedback();
        if total <= 2 {
            let mut small = [callee; 2];
            let mut n = 0;
            if let Some(p) = prefix {
                small[n] = p;
                n += 1;
            }
            for &(_, arg) in args {
                g.expr(arg)?;
                small[n] = g.stage_acc();
                n += 1;
            }
            g.b.call_method_regs(callee, recv, &small[..n], feedback);
            return Ok(Some(feedback));
        }
        let base = g.reserve(total as u32 + 1);
        let top = base.index() + total as i32;
        g.b.move_reg(Reg::new(top), recv);
        let mut slot = top - 1;
        if let Some(p) = prefix {
            g.b.move_reg(Reg::new(slot), p);
            slot -= 1;
        }
        for &(_, arg) in args {
            g.expr(arg)?;
            g.b.store(Reg::new(slot));
            slot -= 1;
        }
        g.b.call(callee, RegList::new(base, total as u32 + 1), feedback);
        Ok(Some(feedback))
    }

    fn tail_loop_args(
        g: &mut TempScope<'_, Self>,
        args: &[(bool, Expr<'a>)],
        rebind_self: bool,
    ) -> Result<(), CompileError> {
        let Some(label) = g.loop_label else {
            return g.err_node(g.tree.root_id(), "tail loop outside a loop frame");
        };
        debug_assert_eq!(args.len(), g.frame.params.len());
        let count = args.len();
        let mut params = Vec::with_capacity(count);
        for &binding in &g.frame.params {
            let Location::Reg(reg) = g.plan.location(binding) else {
                return g.err_node(g.tree.root_id(), "tail loop parameter is not in a register");
            };
            params.push(reg);
        }
        let staged = count.saturating_sub(1);
        let base = g.reserve(staged as u32);
        for (index, &(_, arg)) in args.iter().enumerate() {
            g.expr(arg)?;
            if index == staged {
                g.b.store(params[index]);
            } else {
                g.b.store(Reg::new(base.index() + index as i32));
            }
        }
        for (index, param) in params.iter().take(staged).enumerate() {
            g.b.move_reg(*param, Reg::new(base.index() + index as i32));
        }
        if rebind_self && let Some(binding) = g.frame.self_binding {
            g.b.load_current_closure();
            g.store_binding(binding)?;
        }
        g.b.jump_loop(label);
        Ok(())
    }

    fn guarded_tail_args(
        g: &mut TempScope<'_, Self>,
        callee: Reg,
        receiver: Reg,
        args: &[(bool, Expr<'a>)],
        rebind_self: bool,
    ) -> Result<(), CompileError> {
        if g.loop_label.is_none() {
            return g.err_node(g.tree.root_id(), "guarded tail call outside a loop frame");
        }
        debug_assert_eq!(args.len(), g.frame.params.len());
        g.b.tail_guard(callee);
        let slow = g.b.new_label();
        g.b.jump_if_falsy(&slow);
        Self::tail_loop_args(g, args, rebind_self)?;
        g.b.bind(slow);
        Self::call_args(g, callee, Some(receiver), None, args)?;
        Ok(())
    }

    fn emit_send_regs(g: &mut TempScope<'_, Self>, receiver: Reg, method: &[u8], args: &[Reg]) {
        let name = g.b.name(method);
        let load_fb = g.b.new_feedback();
        g.b.load_named_property(receiver, name, load_fb);
        let callee = g.stage_acc();
        let call_fb = g.b.new_feedback();
        g.b.call_method_regs(callee, receiver, args, call_fb);
    }

    fn emit_global_send(g: &mut TempScope<'_, Self>, global: &str, method: &[u8], args: &[Reg]) {
        g.load_global(global);
        let receiver = g.stage_acc();
        Self::emit_send_regs(g, receiver, method, args);
    }

    fn binary_expr(&mut self, expr: BinaryExpr<'a>) -> Result<(), CompileError> {
        let (Some(lhs), Some(rhs), Some(op)) = (expr.lhs(), expr.rhs(), expr.op()) else {
            return self.err_node(expr.syntax().id(), "incomplete binary expression");
        };
        if op == BinaryOp::Pipe {
            return self.pipe_expr(lhs, rhs);
        }
        if matches!(op, BinaryOp::RangeExclusive | BinaryOp::RangeInclusive) {
            return self.range_expr(lhs, rhs, op == BinaryOp::RangeInclusive);
        }
        let mut g = TempScope::new(self);
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            g.expr(lhs)?;
            let value = g.stage_acc();
            let end = g.b.new_label();
            if op == BinaryOp::And {
                g.b.jump_if_falsy(&end);
            } else {
                g.b.jump_if_truthy(&end);
            }
            g.expr(rhs)?;
            g.b.store(value);
            g.b.bind(end);
            g.b.load(value);
            return Ok(());
        }
        g.expr(lhs)?;
        let lhs = g.stage_acc();
        g.expr(rhs)?;
        let rhs = g.stage_acc();
        Self::binary_regs(&mut g, op, lhs, rhs);
        Ok(())
    }

    fn binary_regs(g: &mut TempScope<'_, Self>, op: BinaryOp, lhs: Reg, rhs: Reg) {
        debug_assert!(op.is_dispatch(), "short-circuit operators are control flow");
        let callee = g.reserve(1);
        let name = g.b.name(op.text().as_bytes());
        let feedback = g.b.new_feedback();
        g.b.binary_op(callee, lhs, rhs, name, feedback);
    }

    fn range_expr(
        &mut self,
        lhs: Expr<'a>,
        rhs: Expr<'a>,
        inclusive: bool,
    ) -> Result<(), CompileError> {
        let mut g = TempScope::new(self);
        g.expr(lhs)?;
        let start = g.stage_acc();
        g.expr(rhs)?;
        let end = g.stage_acc();
        if inclusive {
            g.b.load_true();
        } else {
            g.b.load_false();
        }
        let flag = g.stage_acc();
        Self::emit_global_send(&mut g, "Range", b"new", &[start, end, flag]);
        Ok(())
    }

    fn pipe_expr(&mut self, lhs: Expr<'a>, rhs: Expr<'a>) -> Result<(), CompileError> {
        let mut g = TempScope::new(self);
        g.expr(lhs)?;
        let prefix = g.stage_acc();
        match rhs {
            Expr::Match(match_expr) => {
                if match_expr.scrutinee().is_some() {
                    return g.err_node(
                        match_expr.syntax().id(),
                        "pipe into match requires a subjectless match",
                    );
                }
                g.match_expr(match_expr, Some(prefix), false)
            }
            Expr::Call(call) => {
                let Some(callee_expr) = call.receiver() else {
                    return g.err_node(call.syntax().id(), "missing callee");
                };
                let Some(args) = call.args() else {
                    return g.err_node(call.syntax().id(), "missing arguments");
                };
                let args = args.items();
                g.expr(callee_expr)?;
                let callee = g.stage_acc();
                Self::call_args(&mut g, callee, None, Some(prefix), &args)?;
                Ok(())
            }
            Expr::Send(send) => {
                let Some(receiver_expr) = send.receiver() else {
                    return g.err_node(send.syntax().id(), "missing receiver");
                };
                let Some(name) = send.name() else {
                    return g.err_node(send.syntax().id(), "missing method name");
                };
                let Some(args) = send.args() else {
                    return g.err_node(send.syntax().id(), "missing arguments");
                };
                let args = args.items();
                Self::pipe_method(&mut g, receiver_expr, name, &args, prefix)
            }
            Expr::Get(get) => {
                let Some(receiver_expr) = get.receiver() else {
                    return g.err_node(get.syntax().id(), "missing receiver");
                };
                let Some(name) = get.name() else {
                    return g.err_node(get.syntax().id(), "missing property name");
                };
                Self::pipe_method(&mut g, receiver_expr, name, &[], prefix)
            }
            rhs => {
                g.expr(rhs)?;
                let callee = g.stage_acc();
                Self::call_args(&mut g, callee, None, Some(prefix), &[])?;
                Ok(())
            }
        }
    }

    fn pipe_method(
        g: &mut TempScope<'_, Self>,
        receiver_expr: Expr<'a>,
        name: SyntaxToken<'a>,
        args: &[(bool, Expr<'a>)],
        prefix: Reg,
    ) -> Result<(), CompileError> {
        g.expr(receiver_expr)?;
        let receiver = g.stage_acc();
        let name = g.b.name(name.text().as_bytes());
        let load_fb = g.b.new_feedback();
        g.b.load_named_property(receiver, name, load_fb);
        let callee = g.stage_acc();
        Self::call_args(g, callee, Some(receiver), Some(prefix), args)?;
        Ok(())
    }

    fn unary_expr(&mut self, expr: UnaryExpr<'a>) -> Result<(), CompileError> {
        let Some(operand) = expr.operand() else {
            return self.err_node(expr.syntax().id(), "missing operand");
        };
        let Some(op) = expr.op() else {
            return self.err_node(expr.syntax().id(), "unsupported unary operator");
        };
        let mut g = TempScope::new(self);
        g.expr(operand)?;
        let receiver = g.stage_acc();
        let callee = g.reserve(1);
        let name = g.b.name(op.text().as_bytes());
        let feedback = g.b.new_feedback();
        g.b.unary_op(callee, receiver, name, feedback);
        Ok(())
    }

    fn eval_place(g: &mut TempScope<'_, Self>, target: Expr<'a>) -> Result<Place, CompileError> {
        match target {
            Expr::Atom(atom) => Ok(Place::Atom(atom.syntax().id())),
            Expr::Get(get) => {
                let Some(receiver) = get.receiver() else {
                    return g.err_node(target.syntax().id(), "missing receiver");
                };
                let Some(name) = get.name() else {
                    return g.err_node(target.syntax().id(), "missing name");
                };
                g.expr(receiver)?;
                let receiver = g.stage_acc();
                let name = g.b.name(name.text().as_bytes());
                Ok(Place::Named { receiver, name })
            }
            Expr::Index(index) => {
                let Some(receiver) = index.receiver() else {
                    return g.err_node(target.syntax().id(), "missing receiver");
                };
                g.expr(receiver)?;
                let receiver = g.stage_acc();
                g.emit_index_key(index)?;
                let key = g.stage_acc();
                Ok(Place::Indexed { receiver, key })
            }
            _ => g.err_node(target.syntax().id(), "assignment target"),
        }
    }

    fn load_place(&mut self, place: Place) -> Result<(), CompileError> {
        match place {
            Place::Atom(node) => self.load_resolution(node),
            Place::Named { receiver, name } => {
                let feedback = self.b.new_feedback();
                self.b.load_named_property(receiver, name, feedback);
                Ok(())
            }
            Place::Indexed { receiver, key } => {
                self.b.load(key);
                let feedback = self.b.new_feedback();
                self.b.load_indexed(receiver, feedback);
                Ok(())
            }
        }
    }

    fn store_place(&mut self, place: Place) -> Result<(), CompileError> {
        match place {
            Place::Atom(node) => self.store_resolution(node),
            Place::Named { receiver, name } => {
                let feedback = self.b.new_feedback();
                self.b
                    .store_named_property_no_shadow(receiver, name, feedback);
                Ok(())
            }
            Place::Indexed { receiver, key } => {
                let feedback = self.b.new_feedback();
                self.b.store_indexed(receiver, key, feedback);
                Ok(())
            }
        }
    }

    fn assign_expr(&mut self, expr: AssignExpr<'a>) -> Result<(), CompileError> {
        let (Some(target), Some(value), Some(op)) = (expr.place(), expr.value(), expr.op()) else {
            return self.err_node(expr.syntax().id(), "incomplete assignment");
        };
        let mut g = TempScope::new(self);
        let place = Self::eval_place(&mut g, target)?;
        if op == AssignOp::Assign {
            g.expr(value)?;
            if g.b.is_live() {
                g.store_place(place)?;
            }
            return Ok(());
        }
        if matches!(op, AssignOp::And | AssignOp::Or) {
            let skip = g.b.new_label();
            let end = g.b.new_label();
            g.load_place(place)?;
            let old = g.stage_acc();
            if op == AssignOp::And {
                g.b.jump_if_falsy(&skip);
            } else {
                g.b.jump_if_truthy(&skip);
            }
            g.expr(value)?;
            if g.b.is_live() {
                g.store_place(place)?;
                g.b.jump(&end);
            }
            g.b.bind(skip);
            g.b.load(old);
            g.b.bind(end);
            return Ok(());
        }
        let binary = match op {
            AssignOp::Add => BinaryOp::Plus,
            AssignOp::Sub => BinaryOp::Minus,
            AssignOp::Mul => BinaryOp::Star,
            AssignOp::Div => BinaryOp::Slash,
            AssignOp::Rem => BinaryOp::Percent,
            AssignOp::Shl => BinaryOp::ShiftLeft,
            AssignOp::Shr => BinaryOp::ShiftRight,
            AssignOp::BitAnd => BinaryOp::BitAnd,
            AssignOp::BitOr => BinaryOp::BitOr,
            AssignOp::BitXor => BinaryOp::BitXor,
            _ => return g.err_node(expr.syntax().id(), "compound assignment"),
        };
        g.load_place(place)?;
        let old = g.stage_acc();
        g.expr(value)?;
        if !g.b.is_live() {
            return Ok(());
        }
        let rhs = g.stage_acc();
        Self::binary_regs(&mut g, binary, old, rhs);
        g.store_place(place)
    }

    fn object(&mut self, object: Object<'a>) -> Result<(), CompileError> {
        let mut g = TempScope::new(self);
        let has_elements = object.slots().any(|slot| {
            matches!(
                slot,
                SlotEntry::Slot(slot) if slot.kind() == Some(SlotKind::Numeric)
            )
        });
        if object.is_callable() {
            let Some(frame) = g.plan.function_of_node[object.syntax().id().0 as usize] else {
                return g.err_node(object.syntax().id(), "missing object function");
            };
            let index = g.b.constant(Constant::Callable(FunctionId(frame.0)));
            g.b.create_closure(index);
        } else if has_elements {
            g.b.create_empty_array_literal();
        } else {
            g.b.create_empty_object_literal();
        }
        let object_reg = g.stage_acc();
        for slot in object.slots() {
            Self::emit_slot(&mut g, slot, object_reg)?;
        }
        g.b.load(object_reg);
        Ok(())
    }

    fn emit_slot(
        g: &mut TempScope<'_, Self>,
        slot: SlotEntry<'a>,
        object: Reg,
    ) -> Result<(), CompileError> {
        match slot {
            SlotEntry::Slot(slot) => {
                if slot.value().is_none() {
                    let Some(key) = slot.key() else {
                        return g.err_node(slot.syntax().id(), "missing slot key");
                    };
                    let binding = g.binding(key)?;
                    g.load_binding(binding)?;
                    let name = g.b.name(key.text().as_bytes());
                    let feedback = g.b.new_feedback();
                    g.b.define_named_own_property(object, name, 0, feedback);
                    return Ok(());
                }
                let Some(kind) = slot.kind() else {
                    return g.err_node(slot.syntax().id(), "invalid slot");
                };
                let Some(value) = slot.value() else {
                    return g.err_node(slot.syntax().id(), "missing slot value");
                };
                match kind {
                    SlotKind::Named | SlotKind::Quoted => {
                        let name = slot.key_text().unwrap_or_default().as_bytes().to_vec();
                        let name = g.b.name(&name);
                        g.expr(value)?;
                        let feedback = g.b.new_feedback();
                        g.b.define_named_own_property(object, name, 0, feedback);
                    }
                    SlotKind::Parent => {
                        let name = slot.key_text().unwrap_or_default().as_bytes().to_vec();
                        let name = g.b.name(&name);
                        g.expr(value)?;
                        g.b.add_parent(object, name);
                    }
                    SlotKind::Getter | SlotKind::Setter => {
                        let name = slot.key_text().unwrap_or_default().as_bytes().to_vec();
                        let name = g.b.name(&name);
                        g.expr(value)?;
                        let install_accessor = g.builtins.install_accessor;
                        g.b.call_native_staged(
                            install_accessor,
                            &[
                                RtArg::Reg(object),
                                RtArg::Const(name),
                                RtArg::Acc,
                                RtArg::Smi(u32::from(kind == SlotKind::Getter)),
                            ],
                        );
                    }
                    SlotKind::Numeric => {
                        let key = slot.key_text().unwrap_or("0").parse::<i32>().unwrap_or(0);
                        g.b.load_smi(key);
                        let key = g.stage_acc();
                        g.expr(value)?;
                        let feedback = g.b.new_feedback();
                        g.b.define_keyed_own_property(object, key, 0, feedback);
                    }
                }
                Ok(())
            }
        }
    }

    fn bind_pattern_acc(&mut self, pattern: Pattern<'a>) -> Result<(), CompileError> {
        if let Pattern::Name(name) = pattern
            && let Some(token) = name.name()
        {
            let binding = self.binding(token)?;
            self.store_binding(binding)?;
            return Ok(());
        }
        let mut g = TempScope::new(self);
        let value = g.stage_acc();
        g.bind_pattern_with(pattern, value, false, false, b"pattern did not match value")
    }

    fn bind_pattern_with(
        &mut self,
        pattern: Pattern<'a>,
        value: Reg,
        use_selection: bool,
        ignore_unbound: bool,
        message: &[u8],
    ) -> Result<(), CompileError> {
        let done = self.b.new_label();
        let message = self
            .b
            .constant(Constant::String(message.to_vec().into_boxed_slice()));
        let mut build = MatchBuild::new(self, vec![value], message, None, false, done.target());
        build.use_selection = use_selection;
        build.ignore_unbound = ignore_unbound;
        build.add_plan(pattern, None, MatchLeaf::Jump(done.target()))?;
        let root = build.build()?;
        build.emit(root)?;
        self.b.bind(done);
        Ok(())
    }

    fn match_expr(
        &mut self,
        expr: MatchExpr<'a>,
        subject: Option<Reg>,
        tail: bool,
    ) -> Result<(), CompileError> {
        let mut g = TempScope::new(self);
        let arms: Vec<MatchArm<'a>> = expr.arms().collect();
        let mut subjects: Vec<Reg> = Vec::new();
        if let Some(subject) = subject {
            subjects.push(subject);
        } else if let Some(scrutinee) = expr.scrutinee() {
            let mut multi = false;
            match scrutinee {
                Expr::Array(array) => {
                    let elements: Vec<Expr<'a>> = array.elements().collect();
                    if elements.len() > 1
                        && arms.iter().all(|arm| {
                            arm.pattern().is_some_and(|pattern| {
                                supports_multi_pattern(pattern, elements.len(), false)
                            })
                        })
                    {
                        for element in elements {
                            let reg = g.temp();
                            g.expr(element)?;
                            g.b.store(reg);
                            subjects.push(reg);
                        }
                        multi = true;
                    }
                }
                Expr::Tuple(tuple) => {
                    let elements: Vec<Expr<'a>> = tuple.elements().collect();
                    if elements.len() > 1
                        && arms.iter().all(|arm| {
                            arm.pattern().is_some_and(|pattern| {
                                supports_multi_pattern(pattern, elements.len(), true)
                            })
                        })
                    {
                        for element in elements {
                            let reg = g.temp();
                            g.expr(element)?;
                            g.b.store(reg);
                            subjects.push(reg);
                        }
                        multi = true;
                    }
                }
                _ => {}
            }
            if !multi {
                let subject = g.temp();
                g.expr(scrutinee)?;
                g.b.store(subject);
                subjects.push(subject);
            }
        } else {
            if g.frame.params.len() != 1 {
                return g.err_node(
                    expr.syntax().id(),
                    "a match closure must take exactly one parameter",
                );
            }
            let binding = g.frame.params[0];
            let subject = g.temp();
            g.load_binding(binding)?;
            g.b.store(subject);
            subjects.push(subject);
        }
        let result = g.temp();
        g.b.load_null();
        g.b.store(result);
        let end = g.b.new_label();
        let message = Constant::String(b"match: no pattern matched".to_vec().into_boxed_slice());
        let message = g.b.constant(message);
        let mut build =
            MatchBuild::new(&mut g, subjects, message, Some(result), tail, end.target());
        for arm in arms {
            build.add_arm(arm)?;
        }
        let root = build.build()?;
        build.emit(root)?;
        g.b.bind(end);
        g.b.load(result);
        Ok(())
    }

    fn receive_expr(&mut self, expr: ReceiveExpr<'a>, tail: bool) -> Result<(), CompileError> {
        let arms: Vec<MatchArm<'a>> = expr.arms().collect();
        let after = expr.after();
        if arms.is_empty() && after.is_none() {
            return self.err_node(
                expr.syntax().id(),
                "receive requires at least one arm or an after clause",
            );
        }

        let mut g = TempScope::new(self);
        let builtins = g.builtins;
        let result = g.temp();
        g.b.load_null();
        g.b.store(result);

        // Seek to a recorded receive mark if every arm requires matching the same outer binding.
        if let Some(ref_binding) = g.find_common_receive_ref(&arms) {
            g.load_binding(ref_binding)?;
            let ref_reg = g.stage_acc();
            g.b.call_native_staged(builtins.mailbox_seek_ref, &[RtArg::Reg(ref_reg)]);
        } else {
            g.b.call_native_staged(builtins.mailbox_reset, &[]);
        }

        let deadline = if let Some(after) = after {
            let Some(timeout) = after.timeout() else {
                return g.err_node(after.syntax().id(), "missing receive after timeout");
            };
            g.expr(timeout)?;
            let timeout_reg = g.stage_acc();
            g.b.call_native_staged(builtins.mailbox_deadline, &[RtArg::Reg(timeout_reg)]);
            Some(g.stage_acc())
        } else {
            None
        };

        let skip_label = g.b.new_label();
        let timeout_label = g.b.new_label();
        let end = g.b.new_label();
        let msg = g.temp();

        let loop_label = g.b.bind_here();
        if let Some(deadline_reg) = deadline {
            g.b.call_native_staged(builtins.mailbox_wait, &[RtArg::Reg(deadline_reg)]);
        } else {
            g.b.call_native_staged(builtins.mailbox_wait, &[]);
        }
        g.b.jump_if_falsy(&timeout_label);
        g.b.call_native_staged(builtins.mailbox_peek, &[]);
        g.b.store(msg);

        let message = Constant::String(b"receive: no pattern matched".to_vec().into_boxed_slice());
        let message = g.b.constant(message);
        let mut build =
            MatchBuild::new(&mut g, vec![msg], message, Some(result), tail, end.target());
        build.fail_target = Some(skip_label.target());
        build.before_arm = Some(builtins.mailbox_take);
        for arm in arms {
            build.add_arm(arm)?;
        }
        let root = build.build()?;
        build.emit(root)?;

        g.b.bind(skip_label);
        g.b.call_native_staged(builtins.mailbox_skip, &[]);
        g.b.jump(loop_label);

        g.b.bind(timeout_label);
        g.b.call_native_staged(builtins.mailbox_reset, &[]);
        if let Some(after) = after
            && let Some(body) = after.body()
        {
            g.emit_branch_body(body, result, tail, false)?;
        }

        g.b.bind(end);
        g.b.load(result);
        Ok(())
    }

    fn find_common_receive_ref(&self, arms: &[MatchArm<'a>]) -> Option<BindingId> {
        let mut common: Option<Vec<BindingId>> = None;
        for arm in arms {
            let mut refs = Vec::new();
            if let Some(pattern) = arm.pattern() {
                self.collect_pattern_refs(pattern, &mut refs);
            }
            if let Some(guard) = arm.guard()
                && let Some(arm_scope) = self.resolved.scope_of(arm.syntax().id())
            {
                self.collect_guard_refs(guard, arm_scope, &mut refs);
            }
            refs.sort();
            refs.dedup();
            common = Some(match common {
                None => refs,
                Some(existing) => existing
                    .into_iter()
                    .filter(|id| refs.contains(id))
                    .collect(),
            });
            if common.as_ref().is_some_and(Vec::is_empty) {
                return None;
            }
        }
        common.and_then(|refs| refs.into_iter().next())
    }

    fn collect_pattern_refs(&self, pattern: Pattern<'a>, out: &mut Vec<BindingId>) {
        match pattern {
            Pattern::Value(value) => {
                if value.segments().count() == 1
                    && let Some(Resolution::Local(binding) | Resolution::Upvar(binding)) =
                        self.resolved.resolution(value.syntax().id())
                {
                    out.push(binding);
                }
            }
            Pattern::Array(array) => {
                for element in array.elements() {
                    self.collect_pattern_refs(element, out);
                }
            }
            Pattern::Tuple(tuple) => {
                for element in tuple.elements() {
                    self.collect_pattern_refs(element, out);
                }
            }
            Pattern::Paren(paren) => {
                if let Some(inner) = paren.pattern() {
                    self.collect_pattern_refs(inner, out);
                }
            }
            Pattern::Object(object) => {
                for field in object.fields() {
                    if let Some(inner) = field.pattern() {
                        self.collect_pattern_refs(inner, out);
                    }
                }
            }
            Pattern::Alias(alias) => {
                if let Some(inner) = alias.pattern() {
                    self.collect_pattern_refs(inner, out);
                }
            }
            Pattern::Type(typed) => {
                if let Some(inner) = typed.pattern() {
                    self.collect_pattern_refs(inner, out);
                }
            }
            Pattern::Or(or) => {
                let mut shared: Option<Vec<BindingId>> = None;
                for alt in or.alternatives() {
                    let mut branch = Vec::new();
                    self.collect_pattern_refs(alt, &mut branch);
                    shared = Some(match shared {
                        None => branch,
                        Some(prev) => prev.into_iter().filter(|id| branch.contains(id)).collect(),
                    });
                }
                if let Some(shared) = shared {
                    out.extend(shared);
                }
            }
            Pattern::Name(_)
            | Pattern::Wildcard(_)
            | Pattern::Literal(_)
            | Pattern::Atom(_)
            | Pattern::BitString(_) => {}
        }
    }

    fn collect_guard_refs(&self, expr: Expr<'a>, arm_scope: ScopeId, out: &mut Vec<BindingId>) {
        match expr {
            Expr::Paren(paren) => {
                if let Some(inner) = paren.expr() {
                    self.collect_guard_refs(inner, arm_scope, out);
                }
            }
            Expr::Binary(binary) => match binary.op() {
                Some(BinaryOp::And) => {
                    if let Some(lhs) = binary.lhs() {
                        self.collect_guard_refs(lhs, arm_scope, out);
                    }
                    if let Some(rhs) = binary.rhs() {
                        self.collect_guard_refs(rhs, arm_scope, out);
                    }
                }
                Some(BinaryOp::EqEq) => {
                    if let (Some(Expr::Atom(lhs)), Some(Expr::Atom(rhs))) =
                        (binary.lhs(), binary.rhs())
                    {
                        let left = self.resolved.resolution(lhs.syntax().id());
                        let right = self.resolved.resolution(rhs.syntax().id());
                        if let (
                            Some(Resolution::Local(a) | Resolution::Upvar(a)),
                            Some(Resolution::Local(b) | Resolution::Upvar(b)),
                        ) = (left, right)
                        {
                            let a_local = self.resolved.binding(a).scope == arm_scope;
                            let b_local = self.resolved.binding(b).scope == arm_scope;
                            if a_local && !b_local {
                                out.push(b);
                            } else if b_local && !a_local {
                                out.push(a);
                            }
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn if_expr(&mut self, expr: IfExpr<'a>, tail: bool) -> Result<(), CompileError> {
        let Some(condition) = expr.condition() else {
            return self.err_node(expr.syntax().id(), "missing condition");
        };
        let Some(then_branch) = expr.then_branch() else {
            return self.err_node(expr.syntax().id(), "missing then branch");
        };
        let mut g = TempScope::new(self);
        let result = g.temp();
        g.b.load_null();
        g.b.store(result);
        g.expr(condition)?;
        let else_label = g.b.new_label();
        let end = g.b.new_label();
        g.b.jump_if_falsy(&else_label);
        g.inline_body(then_branch, result, tail)?;
        if g.b.is_live() {
            g.b.jump(&end);
        }
        g.b.bind(else_label);
        if let Some(else_branch) = expr.else_branch() {
            g.emit_branch_body(else_branch, result, tail, true)?;
        }
        g.b.bind(end);
        g.b.load(result);
        Ok(())
    }

    fn while_expr(&mut self, expr: WhileExpr<'a>) -> Result<(), CompileError> {
        let Some(condition) = expr.condition() else {
            return self.err_node(expr.syntax().id(), "missing condition");
        };
        let Some(body) = expr.body() else {
            return self.err_node(expr.syntax().id(), "missing loop body");
        };
        let mut g = TempScope::new(self);
        let sink = g.temp();
        let result = g.temp();
        let end = g.b.new_label();
        g.b.load_null();
        g.b.store(result);
        let start = g.b.bind_here();
        Self::with_loop(
            &mut g,
            LoopCtx {
                break_label: end.target(),
                continue_label: start.into(),
                result,
            },
            |g| {
                g.expr(condition)?;
                g.b.jump_if_falsy(&end);
                g.inline_body(body, sink, false)?;
                if g.b.is_live() {
                    g.b.jump_loop(start);
                }
                Ok(())
            },
        )?;
        g.b.bind(end);
        g.b.load(result);
        Ok(())
    }

    fn for_expr(&mut self, expr: ForExpr<'a>) -> Result<(), CompileError> {
        let Some(iterable) = expr.iterable() else {
            return self.err_node(expr.syntax().id(), "missing iterable");
        };
        let Some(body) = expr.body() else {
            return self.err_node(expr.syntax().id(), "missing loop body");
        };
        let mut g = TempScope::new(self);
        let sink = g.temp();
        let result = g.temp();
        let end = g.b.new_label();
        g.expr(iterable)?;
        let source = g.stage_acc();
        Self::emit_send_regs(&mut g, source, b"iterator", &[]);
        let iterator = g.stage_acc();
        g.b.load_null();
        g.b.store(result);
        let start = g.b.bind_here();
        Self::with_loop(
            &mut g,
            LoopCtx {
                break_label: end.target(),
                continue_label: start.into(),
                result,
            },
            |g| {
                Self::emit_send_regs(g, iterator, b"hasNext", &[]);
                g.b.jump_if_falsy(&end);
                Self::emit_send_regs(g, iterator, b"next", &[]);
                let value = g.stage_acc();
                if let Some(pattern) = expr.pattern() {
                    g.bind_pattern_with(
                        pattern,
                        value,
                        false,
                        !body.is_callable(),
                        b"pattern did not match value",
                    )?;
                }
                g.inline_body(body, sink, false)?;
                if g.b.is_live() {
                    g.b.jump_loop(start);
                }
                Ok(())
            },
        )?;
        g.b.bind(end);
        g.b.load(result);
        Ok(())
    }

    fn defer_to_finally(&mut self, exit: DeferredExit, save_acc: bool) -> bool {
        let Some(frame) = self.finalizers.last_mut() else {
            return false;
        };
        if let DeferredExit::Break(idx) | DeferredExit::Continue(idx) = exit
            && idx >= frame.loop_depth
        {
            return false;
        }
        let token = match frame.deferred.iter().position(|e| *e == exit) {
            Some(pos) => pos + 2,
            None => {
                frame.deferred.push(exit);
                frame.deferred.len() + 1
            }
        };
        let (value_reg, token_reg, finally_entry) =
            (frame.value_reg, frame.token_reg, frame.finally_entry);
        if save_acc {
            self.b.store(value_reg);
        }
        self.b.load_smi(token as i32);
        self.b.store(token_reg);
        self.b.jump(finally_entry);
        true
    }

    fn emit_return_acc(&mut self) {
        if !self.defer_to_finally(DeferredExit::Return, true) {
            self.emit_return();
        }
    }

    fn emit_nonlocal_return_acc(&mut self) {
        let mut g = TempScope::new(self);
        let val_reg = g.stage_acc();
        g.b.load_smi(HANDLER_TAG_RETURN);
        let tag_reg = g.stage_acc();
        let unwind_handler = g.builtins.unwind_handler;
        g.b.call_native_staged(unwind_handler, &[RtArg::Reg(tag_reg), RtArg::Reg(val_reg)]);
    }

    fn emit_loop_exit(&mut self, loop_idx: usize, is_break: bool) {
        let exit = if is_break {
            DeferredExit::Break(loop_idx)
        } else {
            DeferredExit::Continue(loop_idx)
        };
        if self.defer_to_finally(exit, is_break) {
            return;
        }
        let ctx = self.loops[loop_idx];
        if is_break {
            self.b.store(ctx.result);
            self.b.jump(ctx.break_label);
        } else {
            self.b.jump(ctx.continue_label);
        }
    }

    fn emit_try_handler_frame(&mut self, expr: TryExpr<'a>) -> Result<(), CompileError> {
        let arms: Vec<TryArm<'a>> = expr.handler_arms().collect();
        let mut g = TempScope::new(self);
        let cond = g.temp();
        let param = g.b.param(0);
        g.b.load(param);
        g.b.store(cond);

        let mut catch_temp_overrides = Vec::new();
        for arm in &arms {
            if !arm.is_signal() {
                let arm_scope = g
                    .resolved
                    .scope_of(arm.syntax().id())
                    .expect("try catch arm scope");
                let bindings: Vec<BindingId> = g.resolved.scope(arm_scope).bindings.clone();
                for binding in bindings {
                    let temp = g.temp();
                    g.binding_overrides.insert(binding, temp);
                    catch_temp_overrides.push(binding);
                }
            }
        }

        let end = g.b.new_label();
        let fail_message = g.b.constant(Constant::String(Box::new([])));
        let completion = g.completion;
        g.b.load_hole();
        g.b.store(completion);
        let mut matcher = MatchBuild::new(
            &mut g,
            vec![cond],
            fail_message,
            Some(completion),
            false,
            end.target(),
        );
        matcher.fail_target = Some(end.target());
        let mut catch_idx = 0i32;
        for arm in arms {
            let Some(pattern) = arm.pattern() else {
                return matcher
                    .function
                    .err_node(arm.syntax().id(), "try arm without a pattern");
            };
            let leaf = if arm.is_signal() {
                MatchLeaf::TrySignal(arm)
            } else {
                let leaf = MatchLeaf::TryCatchLive(catch_idx);
                catch_idx += 1;
                leaf
            };
            matcher.add_plan(pattern, arm.guard(), leaf)?;
        }
        let root = matcher.build()?;
        matcher.emit(root)?;
        g.b.bind(end);
        for binding in catch_temp_overrides {
            g.binding_overrides.remove(&binding);
        }
        Ok(())
    }

    fn direct_signal_body(expr: TryExpr<'a>) -> Option<SignalExpr<'a>> {
        let inner = if let Some(block) = expr.body_block() {
            let mut stmts = block.statements();
            let Stmt::Expr(stmt) = stmts.next()? else {
                return None;
            };
            if stmts.next().is_some() {
                return None;
            }
            stmt.expr()?
        } else {
            expr.body()?
        };
        match inner {
            Expr::Signal(sig) => Some(sig),
            _ => None,
        }
    }

    fn try_expr(&mut self, expr: TryExpr<'a>) -> Result<(), CompileError> {
        let handler_arms: Vec<TryArm<'a>> = expr.handler_arms().collect();
        let restart_arms: Vec<RestartArm<'a>> = expr.restart_arms().collect();
        let finally_body = expr.finally_body();

        let mut g = TempScope::new(self);
        let result = g.temp();
        g.b.load_undefined();
        g.b.store(result);

        let finally_state = finally_body.map(|finally_obj| {
            let token_reg = g.temp();
            let value_reg = g.temp();
            let finally_entry = g.b.new_label();
            let open = g.b.begin_finally();
            g.try_depth += 1;
            let loop_depth = g.loops.len();
            g.finalizers.push(FinallyFrame {
                finally_entry: finally_entry.target(),
                token_reg,
                value_reg,
                loop_depth,
                deferred: Vec::new(),
            });
            (finally_obj, token_reg, value_reg, finally_entry, open)
        });

        let unconditional_catch = expr.is_unconditional_catch().then(|| {
            let open = g.b.begin_try();
            g.try_depth += 1;
            (handler_arms[0], open)
        });
        let handler_state = if unconditional_catch.is_none() && !handler_arms.is_empty() {
            let has_signal = handler_arms.iter().any(|arm| arm.is_signal());
            let catch_arms: Vec<TryArm<'a>> = handler_arms
                .iter()
                .copied()
                .filter(|arm| !arm.is_signal())
                .collect();
            let tag_reg = (has_signal || catch_arms.len() > 1).then(|| g.temp());
            let payload_reg = g.temp();
            let handler_frame =
                g.plan.function_of_node[expr.syntax().id().0 as usize].expect("try handler frame");
            let fn_idx =
                g.b.constant(Constant::Callable(FunctionId(handler_frame.0)));
            let open = g.b.begin_signal(fn_idx, tag_reg);
            g.try_depth += 1;
            Some((has_signal, catch_arms, tag_reg, payload_reg, open))
        } else {
            None
        };

        let direct_signal = (!restart_arms.is_empty())
            .then(|| Self::direct_signal_body(expr))
            .flatten();
        let restart_opens = if !restart_arms.is_empty() {
            let mut meta_consts = Vec::with_capacity(restart_arms.len());
            for arm in &restart_arms {
                let Some(token) = arm.name().and_then(AtomLiteral::name) else {
                    return g.err_node(arm.syntax().id(), "missing restart atom name");
                };
                let name = match token.kind() {
                    SyntaxKind::String => decode_string(token.text()),
                    _ => token.text().as_bytes().to_vec(),
                }
                .into_boxed_slice();
                let (report_text, report_fn) = match arm.report() {
                    Some(report) => match report.string_literal() {
                        Some(tok) => (Some(decode_string(tok.text()).into_boxed_slice()), None),
                        None if report.value().is_some() => (
                            None,
                            Some(FunctionId(
                                g.plan.function_of_node[report.syntax().id().0 as usize]
                                    .expect("restart report thunk")
                                    .0,
                            )),
                        ),
                        None => (None, None),
                    },
                    None => (None, None),
                };
                let test_fn = arm.guard().map(|guard| {
                    FunctionId(
                        g.plan.function_of_node[guard.syntax().id().0 as usize]
                            .expect("restart guard thunk")
                            .0,
                    )
                });
                let constant = if report_text.is_none() && report_fn.is_none() && test_fn.is_none()
                {
                    Constant::Atom(name)
                } else {
                    Constant::RestartMeta(RestartMeta {
                        name,
                        report_text,
                        report_fn,
                        test_fn,
                    })
                };
                meta_consts.push(g.b.constant(constant));
            }

            let cond_reg = if let Some(sig) = direct_signal {
                let Some(value) = sig.value() else {
                    return g.err_node(sig.syntax().id(), "missing signal value");
                };
                g.expr(value)?;
                Some(g.stage_acc())
            } else {
                None
            };

            let mut opens: Vec<_> = meta_consts
                .into_iter()
                .rev()
                .map(|c| g.b.begin_restart(c, cond_reg))
                .collect();
            opens.reverse();
            g.try_depth += 1;
            Some((opens, cond_reg))
        } else {
            None
        };

        if let Some((_, Some(cond_reg))) = &restart_opens {
            if g.b.is_live() {
                g.b.load(*cond_reg);
                g.b.signal();
                g.b.store(result);
            }
        } else if let Some(block) = expr.body_block() {
            g.inline_body(block, result, false)?;
        } else if let Some(body_expr) = expr.body() {
            g.expr(body_expr)?;
            if g.b.is_live() {
                g.b.store(result);
            }
        } else {
            return g.err_node(expr.syntax().id(), "missing try body");
        }

        if let Some((opens, _)) = restart_opens {
            g.try_depth -= 1;
            let ended: Vec<_> = opens.into_iter().map(|open| g.b.end_try(open)).collect();
            let after_restarts = g.b.new_label();
            if g.b.is_live() {
                g.b.jump(&after_restarts);
            }
            let args_reg = g.temp();
            for (arm, end_handle) in restart_arms.into_iter().zip(ended) {
                g.b.handler_entry(end_handle);
                g.b.store(args_reg);
                if let Some(params) = arm.params() {
                    let mut index = 0usize;
                    for param in params.params() {
                        if let Ok(binding) = g.binding(param) {
                            g.b.load_smi(index as i32);
                            let feedback = g.b.new_feedback();
                            g.b.load_indexed(args_reg, feedback);
                            g.store_binding(binding)?;
                        }
                        index += 1;
                    }
                    if let Some(rest) = params.rest()
                        && let Ok(binding) = g.binding(rest)
                    {
                        g.b.array_slice(args_reg, index as u32);
                        g.store_binding(binding)?;
                    }
                }
                if let Some(body) = arm.body() {
                    g.emit_branch_body(body, result, false, false)?;
                }
                if g.b.is_live() {
                    g.b.jump(&after_restarts);
                }
            }
            g.b.bind(after_restarts);
        }

        if let Some((arm, open)) = unconditional_catch {
            g.try_depth -= 1;
            let ended = g.b.end_try(open);
            let after = g.b.new_label();
            if g.b.is_live() {
                g.b.jump(&after);
            }
            g.b.handler_entry(ended);
            if let Some(Pattern::Name(name)) = arm.pattern()
                && let Some(token) = name.name()
                && let Ok(binding) = g.binding(token)
            {
                g.store_binding(binding)?;
            }
            if let Some(body) = arm.body() {
                g.emit_branch_body(body, result, false, false)?;
            }
            g.b.bind(after);
        } else if let Some((has_signal, catch_arms, tag_reg, payload_reg, open)) = handler_state {
            g.try_depth -= 1;
            let ended = g.b.end_try(open);
            let after_handlers = g.b.new_label();
            if g.b.is_live() {
                g.b.jump(&after_handlers);
            }
            g.b.handler_entry(ended);
            g.b.store(payload_reg);
            let nonlocal_return_label = has_signal.then(|| g.b.new_label());
            let abort_value_label = has_signal.then(|| g.b.new_label());
            let arm_labels: Vec<Label> = (0..catch_arms.len()).map(|_| g.b.new_label()).collect();
            if let Some(tag_reg) = tag_reg {
                let min = if has_signal {
                    HANDLER_TAG_RETURN as i64
                } else {
                    0
                };
                let mut cases = Vec::new();
                if let Some(ref lbl) = nonlocal_return_label {
                    cases.push((HANDLER_TAG_RETURN as i64, lbl.target()));
                }
                if let Some(ref lbl) = abort_value_label {
                    cases.push((HANDLER_TAG_ABORT as i64, lbl.target()));
                }
                for (index, lbl) in arm_labels.iter().enumerate() {
                    cases.push((index as i64, lbl.target()));
                }
                let default = abort_value_label
                    .as_ref()
                    .map_or_else(|| after_handlers.target(), Label::target);
                if let Err(err) = g.b.switch_int(tag_reg, min, &cases, default) {
                    return g.err_node(expr.syntax().id(), err.to_string());
                }
            }
            if let Some(lbl) = nonlocal_return_label {
                g.b.bind(lbl);
                g.b.load(payload_reg);
                if matches!(g.frame.kind, FrameKind::TryHandler(_)) {
                    g.emit_nonlocal_return_acc();
                    if g.b.is_live() {
                        g.b.jump(&after_handlers);
                    }
                } else {
                    g.emit_return_acc();
                }
            }
            if let Some(lbl) = abort_value_label {
                g.b.bind(lbl);
                g.b.load(payload_reg);
                g.b.store(result);
                g.b.jump(&after_handlers);
            }
            for (arm, lbl) in catch_arms.into_iter().zip(arm_labels) {
                g.b.bind(lbl);
                if let Some(pattern) = arm.pattern() {
                    g.bind_pattern_with(
                        pattern,
                        payload_reg,
                        false,
                        false,
                        b"catch bind mismatch",
                    )?;
                }
                if let Some(body) = arm.body() {
                    g.emit_branch_body(body, result, false, false)?;
                }
                if g.b.is_live() {
                    g.b.jump(&after_handlers);
                }
            }
            g.b.bind(after_handlers);
        }

        if let Some((finally_obj, token_reg, value_reg, finally_entry, open)) = finally_state {
            let frame = g.finalizers.pop().expect("balanced finally frame");
            g.try_depth -= 1;
            let ended = g.b.end_try(open);
            let after_finally = g.b.new_label();
            if g.b.is_live() {
                g.b.load_smi(0);
                g.b.store(token_reg);
                g.b.jump(&finally_entry);
            }
            g.b.handler_entry(ended);
            g.b.store(value_reg);
            g.b.load_smi(1);
            g.b.store(token_reg);
            g.b.bind(finally_entry);
            let sink = g.temp();
            g.inline_body(finally_obj, sink, false)?;
            if g.b.is_live() {
                if frame.deferred.is_empty() {
                    g.b.load(token_reg);
                    g.b.jump_if_falsy(&after_finally);
                    g.b.load(value_reg);
                    g.b.resume_unwind();
                } else {
                    let resume_lbl = g.b.new_label();
                    let deferred_lbls: Vec<Label> =
                        (0..frame.deferred.len()).map(|_| g.b.new_label()).collect();
                    let mut cases = Vec::with_capacity(frame.deferred.len() + 1);
                    cases.push((1i64, resume_lbl.target()));
                    for (index, lbl) in deferred_lbls.iter().enumerate() {
                        cases.push(((index + 2) as i64, lbl.target()));
                    }
                    if let Err(err) = g.b.switch_int(token_reg, 1, &cases, after_finally.target()) {
                        return g.err_node(expr.syntax().id(), err.to_string());
                    }
                    g.b.bind(resume_lbl);
                    g.b.load(value_reg);
                    g.b.resume_unwind();
                    for (exit, lbl) in frame.deferred.into_iter().zip(deferred_lbls) {
                        g.b.bind(lbl);
                        match exit {
                            DeferredExit::Return => {
                                g.b.load(value_reg);
                                g.emit_return_acc();
                            }
                            DeferredExit::Break(idx) => {
                                g.b.load(value_reg);
                                g.emit_loop_exit(idx, true);
                            }
                            DeferredExit::Continue(idx) => g.emit_loop_exit(idx, false),
                        }
                    }
                }
            }
            g.b.bind(after_finally);
        }

        g.b.load(result);
        Ok(())
    }

    fn signal_expr(&mut self, expr: SignalExpr<'a>) -> Result<(), CompileError> {
        let Some(value) = expr.value() else {
            return self.err_node(expr.syntax().id(), "missing signal value");
        };
        self.expr(value)?;
        if self.b.is_live() {
            self.b.signal();
        }
        Ok(())
    }
}

impl<'a, 'f> MatchBuild<'a, 'f> {
    fn new(
        function: &'f mut FunctionGen<'a>,
        subjects: Vec<Reg>,
        fail_message: ConstIdx,
        result: Option<Reg>,
        tail: bool,
        end: JumpTarget,
    ) -> Self {
        let mut function = TempScope::new(function);
        let hole = function.temp();
        let mut occurrences = Vec::with_capacity(subjects.len());
        let mut occurrence_ids = HashMap::new();
        for (index, _) in subjects.iter().enumerate() {
            let root = MatchOccurrence {
                base: None,
                access: MatchAccess::Root(index as u32),
            };
            occurrence_ids.insert(root, index as u32);
            occurrences.push(root);
        }
        let subject_count = subjects.len();
        Self {
            function,
            hole,
            plans: Vec::new(),
            fail_message,
            fail_target: None,
            before_arm: None,
            result,
            tail,
            use_selection: false,
            ignore_unbound: false,
            end,
            occurrences,
            occurrence_ids,
            occurrence_regs: subjects,
            subjects: subject_count,
            tests: Vec::new(),
            test_ids: HashMap::new(),
            capture_regs: Vec::new(),
            bit_args: Vec::new(),
            values: Vec::new(),
            value_ids: HashMap::new(),
            user_types: Vec::new(),
            user_type_ids: HashMap::new(),
            nodes: Vec::new(),
            switches: Vec::new(),
            atom_switches: Vec::new(),
            next_group: 0,
            memo: HashMap::new(),
            labels: Vec::new(),
            emitted: Vec::new(),
        }
    }

    fn add_plan(
        &mut self,
        pattern: Pattern<'a>,
        guard: Option<Expr<'a>>,
        leaf: MatchLeaf<'a>,
    ) -> Result<(), CompileError> {
        let plan = MatchPlan {
            demands: Vec::new(),
            bindings: Vec::new(),
            bit_bindings: Vec::new(),
            rests: Vec::new(),
            guard,
            leaf,
            group: 0,
        };
        self.add_plans(pattern, plan)?;
        Ok(())
    }

    fn add_arm(&mut self, arm: MatchArm<'a>) -> Result<(), CompileError> {
        let Some(pattern) = arm.pattern() else {
            return self
                .function
                .err_node(arm.syntax().id(), "match arm without a pattern");
        };
        self.add_plan(pattern, arm.guard(), MatchLeaf::Match(arm))
    }

    fn add_plans(&mut self, pattern: Pattern<'a>, plan: MatchPlan<'a>) -> Result<(), CompileError> {
        let group = self.next_group;
        self.next_group += 1;
        let mut plans = if self.subjects > 1 {
            self.lower_multi_pattern(pattern, vec![plan])?
        } else {
            self.lower_pattern(pattern, 0, vec![plan])?
        };
        let mut expected: Option<Vec<BindingId>> = None;
        for plan in &mut plans {
            plan.group = group;
            let mut bindings: Vec<BindingId> = plan
                .bindings
                .iter()
                .map(|(binding, _)| *binding)
                .chain(plan.bit_bindings.iter().map(|(binding, _, _)| *binding))
                .collect();
            bindings.sort();
            if let Some(expected) = &expected {
                if *expected != bindings {
                    return self.function.err_node(
                        pattern.syntax().id(),
                        "or-pattern alternatives must bind the same names",
                    );
                }
            } else {
                expected = Some(bindings);
            }
        }
        self.plans.extend(plans);
        Ok(())
    }

    fn lower_multi_pattern(
        &mut self,
        pattern: Pattern<'a>,
        mut plans: Vec<MatchPlan<'a>>,
    ) -> Result<Vec<MatchPlan<'a>>, CompileError> {
        match pattern {
            Pattern::Wildcard(_) => Ok(plans),
            Pattern::Array(array) => {
                let elements: Vec<Pattern<'a>> = array.elements().collect();
                if array.rest().is_some() || elements.len() != self.subjects {
                    return self.function.err_node(
                        array.syntax().id(),
                        "multi-match array pattern has the wrong shape",
                    );
                }
                for (index, element) in elements.into_iter().enumerate() {
                    plans = self.lower_pattern(element, index as u32, plans)?;
                }
                Ok(plans)
            }
            Pattern::Tuple(tuple) => {
                let elements: Vec<Pattern<'a>> = tuple.elements().collect();
                if elements.len() != self.subjects {
                    return self.function.err_node(
                        tuple.syntax().id(),
                        "multi-match tuple pattern has the wrong shape",
                    );
                }
                for (index, element) in elements.into_iter().enumerate() {
                    plans = self.lower_pattern(element, index as u32, plans)?;
                }
                Ok(plans)
            }
            Pattern::Paren(paren) => {
                if let Some(inner) = paren.pattern() {
                    self.lower_multi_pattern(inner, plans)
                } else {
                    Ok(plans)
                }
            }
            Pattern::Or(or) => {
                let mut result = Vec::new();
                for alternative in or.alternatives() {
                    let branch = plans.clone();
                    let mut lowered = self.lower_multi_pattern(alternative, branch)?;
                    result.append(&mut lowered);
                }
                Ok(result)
            }
            _ => self.function.err_node(
                pattern.syntax().id(),
                "multi-match arms must be array patterns",
            ),
        }
    }

    fn pattern_binding(&self, token: SyntaxToken<'a>) -> Result<Option<BindingId>, CompileError> {
        if self.ignore_unbound {
            Ok(self.function.resolved.binding_of_token(token.id()))
        } else {
            self.function.binding(token).map(Some)
        }
    }

    fn lower_pattern(
        &mut self,
        pattern: Pattern<'a>,
        occurrence: u32,
        mut plans: Vec<MatchPlan<'a>>,
    ) -> Result<Vec<MatchPlan<'a>>, CompileError> {
        match pattern {
            Pattern::Name(name) => {
                let Some(token) = name.name() else {
                    return self
                        .function
                        .err_node(name.syntax().id(), "missing binding name");
                };
                if token.text() != "_"
                    && let Some(binding) = self.pattern_binding(token)?
                {
                    for plan in &mut plans {
                        plan.bindings.push((binding, occurrence));
                    }
                }
                Ok(plans)
            }
            Pattern::Wildcard(_) => Ok(plans),
            Pattern::Literal(literal) => {
                let literal = self.literal_key(literal)?;
                let test = self.intern_test(occurrence, MatchTestKind::Literal(literal));
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                Ok(plans)
            }
            Pattern::Alias(alias) => {
                let mut plans = if let Some(inner) = alias.pattern() {
                    self.lower_pattern(inner, occurrence, plans)?
                } else {
                    plans
                };
                if let Some(token) = alias.alias()
                    && let Some(binding) = self.pattern_binding(token)?
                {
                    for plan in &mut plans {
                        plan.bindings.push((binding, occurrence));
                    }
                }
                Ok(plans)
            }
            Pattern::Type(typed) => {
                let type_id = self.intern_user_type(typed)?;
                let test = self.intern_test(occurrence, MatchTestKind::UserType(type_id));
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                if let Some(inner) = typed.pattern() {
                    plans = self.lower_pattern(inner, occurrence, plans)?;
                }
                Ok(plans)
            }
            Pattern::Object(object) => {
                let test = self.intern_test(occurrence, MatchTestKind::IsObject);
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                if !self.use_selection && !object.has_rest() {
                    let named = object
                        .fields()
                        .filter(|field| {
                            field
                                .key()
                                .is_some_and(|key| key.kind() != SyntaxKind::Number)
                        })
                        .count();
                    let test = self.intern_test(occurrence, MatchTestKind::OwnSlotCountEq(named));
                    for plan in &mut plans {
                        Self::push_demand(plan, test);
                    }
                }
                for field in object.fields() {
                    if self.use_selection && field.is_self() {
                        let binding = if let Some(token) = field.alias() {
                            self.function.binding(token)?
                        } else {
                            match self.function.resolved.resolution(field.syntax().id()) {
                                Some(Resolution::Local(binding) | Resolution::Upvar(binding)) => {
                                    binding
                                }
                                _ => {
                                    return self.function.err_node(
                                        field.syntax().id(),
                                        "cannot infer a name for `self`; write `self as name`",
                                    );
                                }
                            }
                        };
                        for plan in &mut plans {
                            plan.bindings.push((binding, occurrence));
                        }
                        continue;
                    }
                    let Some(key) = field.key() else {
                        return self
                            .function
                            .err_node(field.syntax().id(), "missing pattern field key");
                    };
                    let child = match key.kind() {
                        SyntaxKind::Number => {
                            let index = key.text().parse::<usize>().unwrap_or(0);
                            self.intern_occurrence(occurrence, MatchAccess::Index(index))
                        }
                        SyntaxKind::String => {
                            let name = decode_string(key.text());
                            let name = self.function.b.name(&name);
                            self.intern_occurrence(occurrence, MatchAccess::Slot(name))
                        }
                        _ => {
                            let name = self.function.b.name(key.text().as_bytes());
                            self.intern_occurrence(occurrence, MatchAccess::Slot(name))
                        }
                    };
                    let present = self.intern_test(
                        child,
                        if self.use_selection {
                            MatchTestKind::PresentProperty
                        } else {
                            MatchTestKind::Present
                        },
                    );
                    for plan in &mut plans {
                        Self::push_demand(plan, present);
                    }
                    if let Some(inner) = field.pattern() {
                        plans = self.lower_pattern(inner, child, plans)?;
                    } else {
                        let Some(token) = field.alias().or_else(|| field.key()) else {
                            return self
                                .function
                                .err_node(field.syntax().id(), "missing field binding");
                        };
                        if token.kind().is_name()
                            && token.text() != "_"
                            && let Some(binding) = self.pattern_binding(token)?
                        {
                            for plan in &mut plans {
                                plan.bindings.push((binding, child));
                            }
                        }
                    }
                }
                Ok(plans)
            }
            Pattern::Array(array) => {
                let source = self.intern_occurrence(occurrence, MatchAccess::ArraySource);
                let test = self.intern_test(source, MatchTestKind::ArraySource);
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                let elements: Vec<Pattern<'a>> = array.elements().collect();
                let rest = array.rest();
                if rest.is_some() {
                    if !elements.is_empty() {
                        let test =
                            self.intern_test(source, MatchTestKind::LengthAtLeast(elements.len()));
                        for plan in &mut plans {
                            Self::push_demand(plan, test);
                        }
                    }
                } else {
                    let test = self.intern_test(source, MatchTestKind::LengthEq(elements.len()));
                    for plan in &mut plans {
                        Self::push_demand(plan, test);
                    }
                }
                for (index, element) in elements.iter().enumerate() {
                    let child = self.intern_occurrence(source, MatchAccess::Index(index));
                    let present = self.intern_test(child, MatchTestKind::Present);
                    for plan in &mut plans {
                        Self::push_demand(plan, present);
                    }
                    plans = self.lower_pattern(*element, child, plans)?;
                }
                if let Some(rest) = rest {
                    if elements.len() > u16::MAX as usize {
                        return self
                            .function
                            .err_node(array.syntax().id(), "array rest start is too large");
                    }
                    if let Some(binding) = self.pattern_binding(rest)? {
                        for plan in &mut plans {
                            plan.rests.push((binding, source, elements.len()));
                        }
                    }
                }
                Ok(plans)
            }
            Pattern::Tuple(tuple) => {
                let test = self.intern_test(occurrence, MatchTestKind::IsTuple);
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                let elements: Vec<Pattern<'a>> = tuple.elements().collect();
                let len_test =
                    self.intern_test(occurrence, MatchTestKind::LengthEq(elements.len()));
                for plan in &mut plans {
                    Self::push_demand(plan, len_test);
                }
                for (index, element) in elements.iter().enumerate() {
                    let child = self.intern_occurrence(occurrence, MatchAccess::Index(index));
                    let present = self.intern_test(child, MatchTestKind::Present);
                    for plan in &mut plans {
                        Self::push_demand(plan, present);
                    }
                    plans = self.lower_pattern(*element, child, plans)?;
                }
                Ok(plans)
            }
            Pattern::Paren(paren) => {
                if let Some(inner) = paren.pattern() {
                    self.lower_pattern(inner, occurrence, plans)
                } else {
                    Ok(plans)
                }
            }
            Pattern::BitString(bits) => {
                let mut segments: Vec<bit_program::Segment> = Vec::new();
                let mut captures: Vec<(BindingId, u32)> = Vec::new();
                let mut earlier: Vec<(String, u32)> = Vec::new();
                let mut extra: Vec<Reg> = Vec::new();
                let mut declared: HashSet<String> = HashSet::new();
                for segment in bits.segments() {
                    if let Some(Pattern::Name(name)) = segment.pattern()
                        && let Some(token) = name.name()
                    {
                        declared.insert(token.text().to_string());
                    }
                }
                let mut capture_index = 0u32;
                for segment in bits.segments() {
                    let Some(pattern) = segment.pattern() else {
                        return self
                            .function
                            .err_node(segment.syntax().id(), "missing bit segment pattern");
                    };
                    let (kind, signed, little, unit) = self
                        .function
                        .bit_type(segment.syntax().id(), segment.type_tokens())?;
                    let mut descriptor = Segment {
                        kind,
                        flags: SegmentFlags::empty(),
                        size_form: SizeForm::Default,
                        size: 0,
                        unit,
                        literal: 0,
                    };
                    if signed {
                        descriptor.flags |= SegmentFlags::SIGNED;
                    }
                    if little {
                        descriptor.flags |= SegmentFlags::LITTLE;
                    }
                    match pattern {
                        Pattern::Name(name) => {
                            let Some(token) = name.name() else {
                                return self
                                    .function
                                    .err_node(name.syntax().id(), "missing bit segment name");
                            };
                            if token.text() != "_" {
                                descriptor.flags |= SegmentFlags::CAPTURE;
                                if let Some(binding) = self.pattern_binding(token)? {
                                    captures.push((binding, capture_index));
                                }
                                earlier.push((token.text().to_string(), capture_index));
                            }
                        }
                        Pattern::Wildcard(_) => {}
                        Pattern::Literal(literal) => {
                            let mut tokens = literal.syntax().tokens();
                            let mut negative = false;
                            let Some(token) = tokens.next() else {
                                return self
                                    .function
                                    .err_node(literal.syntax().id(), "empty segment literal");
                            };
                            let value = if token.kind() == SyntaxKind::Minus {
                                negative = true;
                                let Some(token) = tokens.next() else {
                                    return self
                                        .function
                                        .err_node(literal.syntax().id(), "empty segment literal");
                                };
                                token
                            } else {
                                token
                            };
                            if value.kind() != SyntaxKind::Number {
                                return self.function.err_node(
                                    literal.syntax().id(),
                                    "only numeric bit segment literals are supported",
                                );
                            }
                            if kind == SegmentKind::Float {
                                let mut parsed = value.text().parse::<f64>().unwrap_or(f64::NAN);
                                if negative {
                                    parsed = -parsed;
                                }
                                descriptor.flags |= SegmentFlags::FLOAT_LITERAL;
                                descriptor.literal = parsed.to_bits();
                            } else {
                                let mut parsed = value.text().parse::<i64>().unwrap_or(0);
                                if negative {
                                    parsed = -parsed;
                                }
                                descriptor.flags |= SegmentFlags::LITERAL;
                                descriptor.literal = parsed as u64;
                            }
                        }
                        _ => {
                            return self.function.err_node(
                                segment.syntax().id(),
                                "unsupported bit segment pattern",
                            );
                        }
                    }
                    if let Some(size) = segment.size() {
                        match size {
                            Expr::Atom(atom) => {
                                let Some(token) = atom.token() else {
                                    return self
                                        .function
                                        .err_node(size.syntax().id(), "empty bit size");
                                };
                                match token.kind() {
                                    SyntaxKind::Number => {
                                        descriptor.size_form = SizeForm::Literal;
                                        descriptor.size = token.text().parse::<u32>().unwrap_or(0);
                                    }
                                    SyntaxKind::Ident => {
                                        if let Some((_, index)) =
                                            earlier.iter().find(|(name, _)| name == token.text())
                                        {
                                            descriptor.size_form = SizeForm::Capture;
                                            descriptor.size = *index;
                                        } else if declared.contains(token.text()) {
                                            return self.function.err_node(
                                                size.syntax().id(),
                                                "bit size must reference an earlier segment",
                                            );
                                        } else {
                                            self.function.load_resolution(atom.syntax().id())?;
                                            let reg = self.function.stage_acc();
                                            descriptor.size_form = SizeForm::Arg;
                                            descriptor.size = 2 + extra.len() as u32;
                                            extra.push(reg);
                                        }
                                    }
                                    _ => {
                                        return self.function.err_node(
                                            size.syntax().id(),
                                            "unsupported bit size expression",
                                        );
                                    }
                                }
                            }
                            _ => {
                                return self.function.err_node(
                                    size.syntax().id(),
                                    "unsupported bit size expression",
                                );
                            }
                        }
                    }
                    if descriptor.flags.contains(SegmentFlags::CAPTURE) {
                        capture_index += 1;
                    }
                    segments.push(descriptor);
                }
                let program = self.function.b.constant(Constant::Bytes(
                    bit_program::encode(&segments).into_boxed_slice(),
                ));
                let args = self.bit_args.len() as u32;
                self.bit_args.push(extra);
                let test = self.intern_test(occurrence, MatchTestKind::BitMatch(program, args));
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                    for (binding, index) in &captures {
                        plan.bit_bindings.push((*binding, test, *index));
                    }
                }
                Ok(plans)
            }
            Pattern::Atom(atom) => {
                let Some(token) = atom.name() else {
                    return self
                        .function
                        .err_node(atom.syntax().id(), "missing atom name");
                };
                let name = match token.kind() {
                    SyntaxKind::String => decode_string(token.text()),
                    _ => token.text().as_bytes().to_vec(),
                };
                let index = self
                    .function
                    .b
                    .constant(Constant::Atom(name.into_boxed_slice()));
                let test = self.intern_test(
                    occurrence,
                    MatchTestKind::Literal(MatchLiteral::Atom(index)),
                );
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                Ok(plans)
            }
            Pattern::Value(value) => {
                let value_id = self.intern_value(value.syntax().id())?;
                let test = self.intern_test(occurrence, MatchTestKind::Value(value_id));
                for plan in &mut plans {
                    Self::push_demand(plan, test);
                }
                Ok(plans)
            }
            Pattern::Or(or) => {
                let mut result = Vec::new();
                for alternative in or.alternatives() {
                    let branch = plans.clone();
                    let mut lowered = self.lower_pattern(alternative, occurrence, branch)?;
                    result.append(&mut lowered);
                }
                Ok(result)
            }
        }
    }

    fn literal_key(
        &mut self,
        literal: kette_syntax::ast::PatternLiteral<'a>,
    ) -> Result<MatchLiteral, CompileError> {
        let mut tokens = literal
            .syntax()
            .tokens()
            .filter(|token| !token.kind().is_trivia());
        let Some(first) = tokens.next() else {
            return self
                .function
                .err_node(literal.syntax().id(), "empty literal pattern");
        };
        let negative = first.kind() == SyntaxKind::Minus;
        let Some(token) = (if negative { tokens.next() } else { Some(first) }) else {
            return self
                .function
                .err_node(literal.syntax().id(), "empty literal pattern");
        };
        match token.kind() {
            SyntaxKind::Number => {
                let mut number = token.text().parse::<f64>().unwrap_or(0.0);
                if negative {
                    number = -number;
                }
                if let Some(smi) = Smi::from_f64(number) {
                    Ok(MatchLiteral::Smi(smi.value()))
                } else {
                    Ok(MatchLiteral::Float(number.to_bits()))
                }
            }
            SyntaxKind::String => {
                let text = decode_string(token.text());
                let index = self
                    .function
                    .b
                    .constant(Constant::Utf8String(text.into_boxed_slice()));
                Ok(MatchLiteral::String(index))
            }
            SyntaxKind::Character => {
                let Some(value) = decode_char(token.text()) else {
                    return self.function.err_node(
                        literal.syntax().id(),
                        "character literal must contain exactly one Unicode scalar",
                    );
                };
                Ok(MatchLiteral::Smi(value as i64))
            }
            SyntaxKind::True => Ok(MatchLiteral::True),
            SyntaxKind::False => Ok(MatchLiteral::False),
            SyntaxKind::Null => Ok(MatchLiteral::Null),
            SyntaxKind::Ident if token.text() == "undefined" => Ok(MatchLiteral::Undefined),
            _ => self
                .function
                .err_node(literal.syntax().id(), "unsupported literal pattern"),
        }
    }

    fn intern_user_type(&mut self, typed: PatternType<'a>) -> Result<u32, CompileError> {
        let node = typed.syntax().id();
        let Some(token) = typed.type_name() else {
            return self
                .function
                .err_node(node, "type pattern needs a type name");
        };
        let name = self.function.b.name(token.text().as_bytes());
        let key = (self.function.resolved.resolution(node), name);
        if let Some(&id) = self.user_type_ids.get(&key) {
            return Ok(id);
        }
        let id = self.user_types.len() as u32;
        self.user_types.push(node);
        self.user_type_ids.insert(key, id);
        Ok(id)
    }

    fn intern_value(&mut self, node: NodeId) -> Result<u32, CompileError> {
        let syntax = SyntaxNode::new(self.function.tree, node);
        let Some(value) = PatternValue::cast(syntax) else {
            return self
                .function
                .err_node(node, "invalid runtime value pattern");
        };
        let names: Vec<ConstIdx> = value
            .segments()
            .map(|token| self.function.b.name(token.text().as_bytes()))
            .collect();
        if names.is_empty() {
            return self
                .function
                .err_node(node, "runtime value pattern needs a name");
        }
        if let Some(id) = self.value_ids.get(&names) {
            return Ok(*id);
        }
        let id = self.values.len() as u32;
        self.values.push(MatchValue {
            base: node,
            names: names.clone(),
        });
        self.value_ids.insert(names, id);
        Ok(id)
    }

    fn intern_occurrence(&mut self, base: u32, access: MatchAccess) -> u32 {
        let occurrence = MatchOccurrence {
            base: Some(base),
            access,
        };
        if let Some(id) = self.occurrence_ids.get(&occurrence) {
            return *id;
        }
        let id = self.occurrences.len() as u32;
        self.occurrences.push(occurrence);
        self.occurrence_ids.insert(occurrence, id);
        self.occurrence_regs.push(self.function.temp());
        id
    }

    fn intern_test(&mut self, occurrence: u32, kind: MatchTestKind) -> u32 {
        let test = MatchTest { occurrence, kind };
        if let Some(id) = self.test_ids.get(&test) {
            return *id;
        }
        let id = self.tests.len() as u32;
        self.capture_regs
            .push(if matches!(kind, MatchTestKind::BitMatch(..)) {
                self.function.temp()
            } else {
                Reg::new(0)
            });
        self.tests.push(test);
        self.test_ids.insert(test, id);
        id
    }

    fn push_demand(plan: &mut MatchPlan<'a>, test: u32) {
        if !plan.demands.contains(&test) {
            plan.demands.push(test);
        }
    }

    fn build(&mut self) -> Result<u32, CompileError> {
        let state = MatchState {
            facts: Vec::new(),
            remaining: (0..self.plans.len()).collect(),
        };
        self.compile_state(&state)
    }

    fn compile_state(&mut self, state: &MatchState) -> Result<u32, CompileError> {
        if let Some(node) = self.memo.get(state) {
            return Ok(*node);
        }
        if state.remaining.is_empty() {
            let node = self.new_node(MatchNode::Fail);
            self.memo.insert(state.clone(), node);
            return Ok(node);
        }
        let plan = state.remaining[0];
        if self.plan_complete(state, plan) {
            let group = self.plans[plan].group;
            let is_signal = matches!(self.plans[plan].leaf, MatchLeaf::TrySignal(_));
            let guard = self.plans[plan].guard;
            let fallback = if is_signal || guard.is_some() {
                let mut next_state = state.clone();
                next_state
                    .remaining
                    .retain(|&remaining| self.plans[remaining].group != group);
                Some(self.compile_state(&next_state)?)
            } else {
                None
            };
            let next = is_signal.then(|| fallback.unwrap());
            let node = if let Some(expr) = guard {
                let pass = self.new_node(MatchNode::Leaf {
                    plan,
                    bound: true,
                    next,
                });
                self.new_node(MatchNode::Guard {
                    plan,
                    expr,
                    pass,
                    fail: fallback.unwrap(),
                })
            } else {
                self.new_node(MatchNode::Leaf {
                    plan,
                    bound: false,
                    next,
                })
            };
            self.memo.insert(state.clone(), node);
            return Ok(node);
        }
        let mut selected = None;
        for &demand in &self.plans[plan].demands {
            if self.fact(state, demand).is_none() {
                selected = Some(demand);
                break;
            }
        }
        let Some(test) = selected else {
            let node = self.new_node(MatchNode::Fail);
            self.memo.insert(state.clone(), node);
            return Ok(node);
        };
        if let Some(node) = self.try_switch(state, test)? {
            self.memo.insert(state.clone(), node);
            return Ok(node);
        }
        let mut yes = state.clone();
        self.add_fact(&mut yes, test, true);
        let mut no = state.clone();
        self.add_fact(&mut no, test, false);
        let yes = self.compile_state(&yes)?;
        let no = self.compile_state(&no)?;
        let node = self.new_node(MatchNode::Test { test, yes, no });
        self.memo.insert(state.clone(), node);
        Ok(node)
    }

    fn try_switch(&mut self, state: &MatchState, test: u32) -> Result<Option<u32>, CompileError> {
        let selected = self.tests[test as usize];
        let MatchTestKind::Literal(selected_literal) = selected.kind else {
            return Ok(None);
        };
        if !matches!(
            selected_literal,
            MatchLiteral::Smi(_) | MatchLiteral::Atom(_)
        ) {
            return Ok(None);
        }
        let mut values: Vec<(MatchLiteral, u32)> = Vec::new();
        for &plan in &state.remaining {
            for &demand in &self.plans[plan].demands {
                if self.fact(state, demand).is_some() {
                    continue;
                }
                let candidate = self.tests[demand as usize];
                if candidate.occurrence != selected.occurrence {
                    continue;
                }
                let MatchTestKind::Literal(candidate_literal) = candidate.kind else {
                    continue;
                };
                if !same_switch_literal_kind(selected_literal, candidate_literal) {
                    continue;
                }
                if !values
                    .iter()
                    .any(|(existing, _)| *existing == candidate_literal)
                {
                    values.push((candidate_literal, demand));
                }
            }
        }
        if values.len() < 4 {
            return Ok(None);
        }
        values.sort_by_key(|(value, _)| switch_literal_key(*value));
        if let MatchLiteral::Smi(_) = selected_literal {
            let min = switch_literal_key(values[0].0);
            let max = switch_literal_key(values[values.len() - 1].0);
            let range = max.checked_sub(min).and_then(|range| range.checked_add(1));
            let Some(range) = range else {
                return Ok(None);
            };
            if range > (values.len() as i64) * 2 || range > 1024 {
                return Ok(None);
            }
        }
        let mut cases: Vec<(MatchLiteral, u32)> = Vec::with_capacity(values.len());
        for (value, _) in &values {
            let mut branch = state.clone();
            for (candidate_value, candidate) in &values {
                self.add_fact(&mut branch, *candidate, candidate_value == value);
            }
            let node = self.compile_state(&branch)?;
            cases.push((*value, node));
        }
        let mut default = state.clone();
        for (_, candidate) in &values {
            self.add_fact(&mut default, *candidate, false);
        }
        let default = self.compile_state(&default)?;
        match selected_literal {
            MatchLiteral::Smi(_) => {
                let cases: Vec<(i64, u32)> = cases
                    .into_iter()
                    .map(|(value, node)| (switch_literal_key(value), node))
                    .collect();
                let switch = self.switches.len() as u32;
                self.switches.push(cases);
                Ok(Some(self.new_node(MatchNode::Switch {
                    occurrence: selected.occurrence,
                    switch,
                    default,
                })))
            }
            MatchLiteral::Atom(_) => {
                let mut names: Vec<(Box<[u8]>, u32)> = Vec::with_capacity(cases.len());
                for (value, node) in cases {
                    let MatchLiteral::Atom(index) = value else {
                        unreachable!("atom switch case");
                    };
                    let Some(Constant::Atom(name)) = self.function.b.constant_ref(index) else {
                        return self.function.err_node(
                            self.function.tree.root_id(),
                            "atom switch constant vanished",
                        );
                    };
                    names.push((name.clone(), node));
                }
                let switch = self.atom_switches.len() as u32;
                self.atom_switches.push(names);
                Ok(Some(self.new_node(MatchNode::AtomSwitch {
                    occurrence: selected.occurrence,
                    switch,
                    default,
                })))
            }
            _ => unreachable!("switch literal kind"),
        }
    }

    fn plan_complete(&self, state: &MatchState, plan: usize) -> bool {
        self.plans[plan]
            .demands
            .iter()
            .all(|&test| self.fact(state, test) == Some(true))
    }

    fn fact(&self, state: &MatchState, test: u32) -> Option<bool> {
        state
            .facts
            .binary_search_by_key(&test, |(id, _)| *id)
            .ok()
            .map(|index| state.facts[index].1)
    }

    fn add_fact(&self, state: &mut MatchState, test: u32, value: bool) {
        match state.facts.binary_search_by_key(&test, |(id, _)| *id) {
            Ok(index) => state.facts[index].1 = value,
            Err(index) => state.facts.insert(index, (test, value)),
        }
        if !value {
            state
                .remaining
                .retain(|&plan| !self.plans[plan].demands.contains(&test));
        }
    }

    fn new_node(&mut self, node: MatchNode<'a>) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        id
    }

    fn emit(mut self, root: u32) -> Result<(), CompileError> {
        if self
            .tests
            .iter()
            .any(|test| matches!(test.kind, MatchTestKind::Present))
        {
            self.function.b.load_hole();
            self.function.b.store(self.hole);
        }
        self.labels = (0..self.nodes.len()).map(|_| None).collect();
        self.emitted = vec![false; self.nodes.len()];
        self.emit_node(root)
    }

    fn label_for(&mut self, node: u32) -> JumpTarget {
        if let Some(label) = &self.labels[node as usize] {
            return label.target();
        }
        let label = self.function.b.new_label();
        let target = label.target();
        self.labels[node as usize] = Some(NodeLabel::Unbound(label));
        target
    }

    fn emit_node(&mut self, node: u32) -> Result<(), CompileError> {
        if self.emitted[node as usize] {
            return Ok(());
        }
        self.emitted[node as usize] = true;
        let bound = match self.labels[node as usize].take() {
            Some(NodeLabel::Unbound(label)) => self.function.b.bind(label),
            Some(NodeLabel::Bound(_)) => unreachable!("node label bound before emission"),
            None => self.function.b.bind_here(),
        };
        self.labels[node as usize] = Some(NodeLabel::Bound(bound));
        match self.nodes[node as usize] {
            MatchNode::Fail => {
                if let Some(target) = self.fail_target {
                    self.function.b.jump(target);
                } else {
                    self.function.b.load_constant(self.fail_message);
                    self.function.b.signal();
                    if self.function.b.is_live() {
                        if let Some(result) = self.result {
                            self.function.b.store(result);
                        }
                        self.function.b.jump(self.end);
                    }
                }
            }
            MatchNode::Test { test, yes, no } => {
                let no_label = self.label_for(no);
                self.emit_test(test, no_label)?;
                let yes_label = self.label_for(yes);
                self.function.b.jump(yes_label);
                self.emit_node(yes)?;
                self.emit_node(no)?;
            }
            MatchNode::Switch {
                occurrence,
                switch,
                default,
            } => {
                let cases = self.switches[switch as usize].clone();
                let default_label = self.label_for(default);
                let targets: Vec<(i64, JumpTarget)> = cases
                    .iter()
                    .map(|(value, node)| (*value, self.label_for(*node)))
                    .collect();
                let value = self.occurrence_regs[occurrence as usize];
                if let Err(error) =
                    self.function
                        .b
                        .switch_int(value, targets[0].0, &targets, default_label)
                {
                    return self
                        .function
                        .err_node(self.function.tree.root_id(), error.to_string());
                }
                for (_, node) in cases {
                    self.emit_node(node)?;
                }
                self.emit_node(default)?;
            }
            MatchNode::AtomSwitch {
                occurrence,
                switch,
                default,
            } => {
                let cases = self.atom_switches[switch as usize].clone();
                let default_label = self.label_for(default);
                let targets: Vec<(Box<[u8]>, JumpTarget)> = cases
                    .iter()
                    .map(|(name, node)| (name.clone(), self.label_for(*node)))
                    .collect();
                let value = self.occurrence_regs[occurrence as usize];
                if let Err(error) = self.function.b.switch_atom(value, &targets, default_label) {
                    return self
                        .function
                        .err_node(self.function.tree.root_id(), error.to_string());
                }
                for (_, node) in cases {
                    self.emit_node(node)?;
                }
                self.emit_node(default)?;
            }
            MatchNode::Guard {
                plan,
                expr,
                pass,
                fail,
            } => {
                self.emit_bindings(plan)?;
                self.function.expr(expr)?;
                let fail_label = self.label_for(fail);
                self.function.b.jump_if_falsy(fail_label);
                let pass_label = self.label_for(pass);
                self.function.b.jump(pass_label);
                self.emit_node(pass)?;
                self.emit_node(fail)?;
            }
            MatchNode::Leaf { plan, bound, next } => {
                self.emit_leaf(plan, bound, next)?;
                if let Some(next_node) = next {
                    self.emit_node(next_node)?;
                }
            }
        }
        Ok(())
    }

    fn emit_test(&mut self, test: u32, no: JumpTarget) -> Result<(), CompileError> {
        let test_id = test as usize;
        let test = self.tests[test_id];
        let occurrence = self.occurrence_regs[test.occurrence as usize];
        let mut g = self.function.temp_scope();
        match test.kind {
            MatchTestKind::IsObject => {
                let feedback = g.b.new_feedback();
                g.b.test_type(
                    occurrence,
                    occurrence,
                    TestTypeKind::Object as u32,
                    feedback,
                );
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::IsTuple => {
                let feedback = g.b.new_feedback();
                g.b.test_type(occurrence, occurrence, TestTypeKind::Tuple as u32, feedback);
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::ArraySource => {
                let source = self.occurrences[test.occurrence as usize];
                let base = source.base.expect("array source has a base");
                let base = self.occurrence_regs[base as usize];
                let array = g.b.new_label();
                let done = g.b.new_label();
                let feedback = g.b.new_feedback();
                g.b.test_type(base, base, TestTypeKind::Array as u32, feedback);
                g.b.jump_if_truthy(&array);
                let feedback = g.b.new_feedback();
                g.b.test_type(base, base, TestTypeKind::IntoArray as u32, feedback);
                g.b.jump_if_falsy(no);
                FunctionGen::emit_send_regs(&mut g, base, b"intoArray", &[]);
                g.b.store(occurrence);
                g.b.jump(&done);
                g.b.bind(array);
                g.b.load(base);
                g.b.store(occurrence);
                g.b.bind(done);
            }
            MatchTestKind::LengthEq(length) => {
                let feedback = g.b.new_feedback();
                g.b.load_length(occurrence, feedback);
                let current = g.stage_acc();
                g.b.load_smi(length as i32);
                g.b.equal_strict(current);
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::LengthAtLeast(length) => {
                let feedback = g.b.new_feedback();
                g.b.load_length(occurrence, feedback);
                let current = g.stage_acc();
                g.b.load_smi(length as i32);
                g.b.less_than_or_equal(current);
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::OwnSlotCountEq(count) => {
                g.b.own_slot_count(occurrence);
                let current = g.stage_acc();
                g.b.load_smi(count as i32);
                g.b.equal_strict(current);
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::Present => {
                let present = self.occurrences[test.occurrence as usize];
                let base = present.base.expect("present occurrence has a base");
                let base = self.occurrence_regs[base as usize];
                match present.access {
                    MatchAccess::Slot(name) => {
                        g.b.load_own_slot_or_hole(base, name);
                    }
                    MatchAccess::Index(index) => {
                        g.b.load_smi(index as i32);
                        let feedback = g.b.new_feedback();
                        g.b.load_indexed_or_hole(base, feedback);
                    }
                    MatchAccess::Root(_) | MatchAccess::ArraySource => {
                        unreachable!("only slots and indexes are present tests")
                    }
                }
                g.b.store(occurrence);
                g.b.test_reference_equal(self.hole);
                g.b.jump_if_truthy(no);
            }
            MatchTestKind::PresentProperty => {
                let present = self.occurrences[test.occurrence as usize];
                let base = present.base.expect("present occurrence has a base");
                let base = self.occurrence_regs[base as usize];
                match present.access {
                    MatchAccess::Slot(name) => {
                        let feedback = g.b.new_feedback();
                        g.b.load_named_property(base, name, feedback);
                    }
                    MatchAccess::Index(index) => {
                        g.b.load_smi(index as i32);
                        let feedback = g.b.new_feedback();
                        g.b.load_indexed(base, feedback);
                    }
                    MatchAccess::Root(_) | MatchAccess::ArraySource => {
                        unreachable!("only slots and indexes are present tests")
                    }
                }
                g.b.store(occurrence);
                g.b.load_undefined();
                g.b.test_reference_equal(occurrence);
                g.b.jump_if_truthy(no);
            }
            MatchTestKind::Literal(literal) => {
                Self::load_literal(&mut g, literal);
                match literal {
                    MatchLiteral::Smi(_) | MatchLiteral::Float(_) | MatchLiteral::String(_) => {
                        g.b.equal_strict(occurrence);
                    }
                    MatchLiteral::Atom(_)
                    | MatchLiteral::True
                    | MatchLiteral::False
                    | MatchLiteral::Null
                    | MatchLiteral::Undefined => {
                        g.b.test_reference_equal(occurrence);
                    }
                }
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::BitMatch(program, args) => {
                g.b.load_constant(program);
                let program_reg = g.stage_acc();
                let extra = self.bit_args[args as usize].clone();
                let mut call_args = Vec::with_capacity(extra.len() + 2);
                call_args.push(occurrence);
                call_args.push(program_reg);
                call_args.extend(extra);
                FunctionGen::emit_global_send(&mut g, "BitArray", b"match", &call_args);
                g.b.jump_if_nullish(no);
                g.b.store(self.capture_regs[test_id]);
            }
            MatchTestKind::UserType(id) => {
                let node = self.user_types[id as usize];
                g.load_resolution(node)?;
                let ty = g.stage_acc();
                let feedback = g.b.new_feedback();
                g.b.test_type(occurrence, ty, TestTypeKind::User as u32, feedback);
                g.b.jump_if_falsy(no);
            }
            MatchTestKind::Value(id) => {
                let value = &self.values[id as usize];
                let base = value.base;
                let names = value.names.clone();
                g.load_resolution(base)?;
                let mut current = g.stage_acc();
                for name in names.iter().skip(1) {
                    let feedback = g.b.new_feedback();
                    g.b.load_named_property(current, *name, feedback);
                    current = g.stage_acc();
                }
                g.b.load(current);
                g.b.equal_strict(occurrence);
                g.b.jump_if_falsy(no);
            }
        }
        Ok(())
    }

    fn load_literal(function: &mut FunctionGen<'a>, literal: MatchLiteral) {
        match literal {
            MatchLiteral::Smi(value) => function.b.load_i64(value),
            MatchLiteral::Float(bits) => function.number(f64::from_bits(bits)),
            MatchLiteral::String(index) | MatchLiteral::Atom(index) => {
                function.b.load_constant(index);
            }
            MatchLiteral::True => function.b.load_true(),
            MatchLiteral::False => function.b.load_false(),
            MatchLiteral::Null => function.b.load_null(),
            MatchLiteral::Undefined => function.b.load_undefined(),
        }
    }

    fn emit_bindings(&mut self, plan: usize) -> Result<(), CompileError> {
        let bindings = self.plans[plan].bindings.clone();
        let rests = self.plans[plan].rests.clone();
        for (binding, occurrence) in bindings {
            self.function
                .b
                .load(self.occurrence_regs[occurrence as usize]);
            self.function.store_binding(binding)?;
        }
        for (binding, occurrence, start) in rests {
            let source = self.occurrence_regs[occurrence as usize];
            self.function.b.array_slice(source, start as u32);
            self.function.store_binding(binding)?;
        }
        for (binding, test, index) in self.plans[plan].bit_bindings.clone() {
            let capture = self.capture_regs[test as usize];
            self.function.b.load_smi(index as i32);
            let feedback = self.function.b.new_feedback();
            self.function.b.load_indexed(capture, feedback);
            self.function.store_binding(binding)?;
        }
        Ok(())
    }

    fn emit_leaf(
        &mut self,
        plan: usize,
        bound: bool,
        next: Option<u32>,
    ) -> Result<(), CompileError> {
        if !bound {
            self.emit_bindings(plan)?;
        }
        match self.plans[plan].leaf {
            MatchLeaf::Match(arm) => {
                if let Some(native) = self.before_arm {
                    self.function.b.call_native_staged(native, &[]);
                }
                let Some(result) = self.result else {
                    return self
                        .function
                        .err_node(arm.syntax().id(), "missing match result register");
                };
                if let Some(body) = arm.body() {
                    self.function
                        .emit_branch_body(body, result, self.tail, false)?;
                }
                if self.function.b.is_live() {
                    self.function.b.jump(self.end);
                }
            }
            MatchLeaf::TrySignal(arm) => {
                // Keep `completion` at `the_hole` so falling off the arm declines.
                let target = next.map_or(self.end, |node| self.label_for(node));
                let mut g = self.function.temp_scope();
                let sink = g.temp();
                if let Some(body) = arm.body() {
                    g.emit_branch_body(body, sink, false, false)?;
                }
                if g.b.is_live() {
                    g.b.jump(target);
                }
            }
            MatchLeaf::TryCatchLive(catch_index) => {
                let subject = self.occurrence_regs[0];
                let unwind_handler = self.function.builtins.unwind_handler;
                let mut g = self.function.temp_scope();
                g.b.load_smi(catch_index);
                let idx_reg = g.stage_acc();
                g.b.call_native_staged(unwind_handler, &[RtArg::Reg(idx_reg), RtArg::Reg(subject)]);
                if g.b.is_live() {
                    g.b.jump(self.end);
                }
            }
            MatchLeaf::Jump(target) => {
                self.function.b.jump(target);
            }
        }
        Ok(())
    }
}

fn supports_multi_pattern(pattern: Pattern<'_>, count: usize, is_tuple: bool) -> bool {
    match pattern {
        Pattern::Wildcard(_) => true,
        Pattern::Array(array) => {
            !is_tuple && array.rest().is_none() && array.elements().count() == count
        }
        Pattern::Tuple(tuple) => is_tuple && tuple.elements().count() == count,
        Pattern::Paren(paren) => paren
            .pattern()
            .is_some_and(|inner| supports_multi_pattern(inner, count, is_tuple)),
        Pattern::Or(or) => or
            .alternatives()
            .all(|alternative| supports_multi_pattern(alternative, count, is_tuple)),
        _ => false,
    }
}

fn same_switch_literal_kind(left: MatchLiteral, right: MatchLiteral) -> bool {
    matches!(
        (left, right),
        (MatchLiteral::Smi(_), MatchLiteral::Smi(_))
            | (MatchLiteral::Atom(_), MatchLiteral::Atom(_))
    )
}

fn switch_literal_key(literal: MatchLiteral) -> i64 {
    match literal {
        MatchLiteral::Smi(value) => value,
        MatchLiteral::Atom(_) => 0,
        _ => 0,
    }
}

fn decode_string(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let body = if bytes.first().is_some_and(|b| *b == b'"' || *b == b'\'') {
        &bytes[1..bytes.len().saturating_sub(1)]
    } else {
        bytes
    };
    let mut out = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        if body[index] != b'\\' {
            out.push(body[index]);
            index += 1;
            continue;
        }
        index += 1;
        if index >= body.len() {
            break;
        }
        match body[index] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0C),
            b'v' => out.push(0x0B),
            b'0' => out.push(0),
            b'x' => {
                index += 1;
                if index + 2 <= body.len()
                    && let Ok(hex) = std::str::from_utf8(&body[index..index + 2])
                    && let Ok(value) = u8::from_str_radix(hex, 16)
                {
                    out.push(value);
                }
                index += 1;
            }
            b'u' => {
                index += 1;
                if index < body.len() && body[index] == b'{' {
                    index += 1;
                    let start = index;
                    while index < body.len() && body[index] != b'}' {
                        index += 1;
                    }
                    if index < body.len()
                        && let Ok(hex) = std::str::from_utf8(&body[start..index])
                        && let Ok(value) = u32::from_str_radix(hex, 16)
                        && let Some(ch) = char::from_u32(value)
                    {
                        let mut buffer = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    }
                } else if index + 4 <= body.len()
                    && let Ok(hex) = std::str::from_utf8(&body[index..index + 4])
                    && let Ok(value) = u32::from_str_radix(hex, 16)
                    && let Some(ch) = char::from_u32(value)
                {
                    let mut buffer = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    index += 3;
                }
            }
            b'\n' | b'\r' => {}
            other => out.push(other),
        }
        index += 1;
    }
    out
}

fn decode_char(text: &str) -> Option<u32> {
    let bytes = decode_string(text);
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut chars = text.chars();
    let value = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(value as u32)
}

fn encode_utf_string(bytes: &[u8], kind: SegmentKind, little: bool) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out = Vec::new();
    match kind {
        SegmentKind::Utf8 => out.extend_from_slice(bytes),
        SegmentKind::Utf16 => {
            for unit in text.encode_utf16() {
                let encoded = if little {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                out.extend_from_slice(&encoded);
            }
        }
        SegmentKind::Utf32 => {
            for ch in text.chars() {
                let encoded = if little {
                    (ch as u32).to_le_bytes()
                } else {
                    (ch as u32).to_be_bytes()
                };
                out.extend_from_slice(&encoded);
            }
        }
        _ => return None,
    }
    Some(out)
}
