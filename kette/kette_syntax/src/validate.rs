use std::collections::HashMap;

use crate::ast::{
    AstNode, BinaryExpr, CallExpr, Expr, ForExpr, IfExpr, IndexExpr, LetStmt, Object, ObjectEntry,
    SendExpr, SignalExpr, Slot, SlotEntry, SlotKind, Stmt, TryExpr, UnaryExpr, UseStmt, WhileExpr,
};
use crate::{AstChildren, TextRange, Tree};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: TextRange,
    pub message: String,
}

pub fn validate(tree: &Tree) -> Vec<Diagnostic> {
    let mut validator = Validator {
        diagnostics: Vec::new(),
    };
    validator.statements(tree.script().statements());
    validator
        .diagnostics
        .sort_by_key(|diagnostic| diagnostic.range.start);
    validator
        .diagnostics
        .dedup_by(|a, b| a.range == b.range && a.message == b.message);
    validator.diagnostics
}

#[derive(Default)]
struct SlotUsage {
    data: u32,
    parent: u32,
    getter: u32,
    setter: u32,
}

struct Validator {
    diagnostics: Vec<Diagnostic>,
}

impl Validator {
    fn error(&mut self, range: TextRange, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            range,
            message: message.into(),
        });
    }

    fn statements<'a>(&mut self, statements: AstChildren<'a, Stmt<'a>>) {
        for statement in statements {
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: Stmt<'_>) {
        match statement {
            Stmt::Let(statement) => self.let_statement(statement),
            Stmt::Use(statement) => self.use_statement(statement),
            Stmt::Expr(statement) => {
                if let Some(expr) = statement.expr() {
                    self.expr(expr);
                }
            }
        }
    }

    fn let_statement(&mut self, statement: LetStmt<'_>) {
        if let Some(value) = statement.value() {
            self.expr(value);
        }
    }

    fn use_statement(&mut self, statement: UseStmt<'_>) {
        if let Some(selection) = statement.selection() {
            if selection.has_rest() {
                self.error(
                    selection.syntax().text_range(),
                    "`...` is not needed in a `use` selection",
                );
            }
            for field in selection.fields() {
                if field.is_self() && field.pattern().is_some() {
                    self.error(
                        field.syntax().text_range(),
                        "`self` in a `use` selection takes an optional name: `self as name`",
                    );
                }
            }
        }
        if let Some(value) = statement.value() {
            self.expr(value);
        }
    }

    fn expr(&mut self, expr: Expr<'_>) {
        match expr {
            Expr::Atom(_) | Expr::AtomLiteral(_) => {}
            Expr::Paren(paren) => {
                if let Some(inner) = paren.expr() {
                    self.expr(inner);
                }
            }
            Expr::Object(object) => self.object(object, false),
            Expr::Array(array) => {
                for element in array.elements() {
                    self.expr(element);
                }
            }
            Expr::Tuple(tuple) => {
                for element in tuple.elements() {
                    self.expr(element);
                }
            }
            Expr::BitString(bits) => {
                for segment in bits.segments() {
                    if let Some(value) = segment.value() {
                        self.expr(value);
                    }
                    if let Some(size) = segment.size() {
                        self.expr(size);
                    }
                }
            }
            Expr::If(expr) => self.if_expr(expr),
            Expr::While(expr) => self.while_expr(expr),
            Expr::For(expr) => self.for_expr(expr),
            Expr::Try(expr) => self.try_expr(expr),
            Expr::Signal(expr) => self.signal_expr(expr),
            Expr::Return(statement) => {
                if let Some(value) = statement.value() {
                    self.expr(value);
                }
            }
            Expr::Break(statement) => {
                if let Some(value) = statement.value() {
                    self.expr(value);
                }
            }
            Expr::Continue(_) => {}
            Expr::Unary(expr) => self.unary_expr(expr),
            Expr::Binary(expr) => self.binary_expr(expr),
            Expr::Assign(expr) => {
                if let Some(place) = expr.place() {
                    self.expr(place);
                }
                if let Some(value) = expr.value() {
                    self.expr(value);
                }
            }
            Expr::Get(expr) => {
                if let Some(receiver) = expr.receiver() {
                    self.expr(receiver);
                }
            }
            Expr::Index(expr) => self.index_expr(expr),
            Expr::Send(expr) => self.send_expr(expr),
            Expr::Call(expr) => self.call_expr(expr),
            Expr::Match(expr) => {
                if let Some(scrutinee) = expr.scrutinee() {
                    self.expr(scrutinee);
                }
                for arm in expr.arms() {
                    if let Some(guard) = arm.guard() {
                        self.expr(guard);
                    }
                    if let Some(body) = arm.body() {
                        self.expr(body);
                    }
                }
            }
            Expr::Receive(expr) => {
                for arm in expr.arms() {
                    if let Some(guard) = arm.guard() {
                        self.expr(guard);
                    }
                    if let Some(body) = arm.body() {
                        self.expr(body);
                    }
                }
                if let Some(after) = expr.after() {
                    if let Some(timeout) = after.timeout() {
                        self.expr(timeout);
                    }
                    if let Some(body) = after.body() {
                        self.expr(body);
                    }
                }
            }
        }
    }

    fn unary_expr(&mut self, expr: UnaryExpr<'_>) {
        if let Some(operand) = expr.operand() {
            self.expr(operand);
        }
    }

    fn binary_expr(&mut self, expr: BinaryExpr<'_>) {
        if let Some(lhs) = expr.lhs() {
            self.expr(lhs);
        }
        if let Some(rhs) = expr.rhs() {
            self.expr(rhs);
        }
    }

    fn index_expr(&mut self, expr: IndexExpr<'_>) {
        if let Some(receiver) = expr.receiver() {
            self.expr(receiver);
        }
        if let Some(index) = expr.index() {
            self.expr(index);
        }
    }

    fn send_expr(&mut self, expr: SendExpr<'_>) {
        if let Some(receiver) = expr.receiver() {
            self.expr(receiver);
        }
        if let Some(args) = expr.args() {
            for arg in args.args() {
                self.expr(arg);
            }
        }
    }

    fn call_expr(&mut self, expr: CallExpr<'_>) {
        if let Some(receiver) = expr.receiver() {
            self.expr(receiver);
        }
        if let Some(args) = expr.args() {
            for arg in args.args() {
                self.expr(arg);
            }
        }
    }

    fn signal_expr(&mut self, expr: SignalExpr<'_>) {
        if let Some(value) = expr.value() {
            self.expr(value);
        }
    }

    fn if_expr(&mut self, expr: IfExpr<'_>) {
        if let Some(condition) = expr.condition() {
            self.expr(condition);
        }
        if let Some(then_branch) = expr.then_branch() {
            self.object(then_branch, true);
        }
        if let Some(else_branch) = expr.else_branch() {
            match else_branch {
                Expr::Object(object) => self.object(object, true),
                other => self.expr(other),
            }
        }
    }

    fn while_expr(&mut self, expr: WhileExpr<'_>) {
        if let Some(condition) = expr.condition() {
            self.expr(condition);
        }
        if let Some(body) = expr.body() {
            self.object(body, true);
        }
    }

    fn for_expr(&mut self, expr: ForExpr<'_>) {
        if let Some(iterable) = expr.iterable() {
            self.expr(iterable);
        }
        if let Some(body) = expr.body() {
            self.object(body, true);
        }
    }

    fn try_expr(&mut self, expr: TryExpr<'_>) {
        if let Some(body) = expr.body_block() {
            self.object(body, true);
        } else if let Some(body) = expr.body() {
            self.expr(body);
        }
        for arm in expr.handler_arms() {
            if let Some(guard) = arm.guard() {
                self.expr(guard);
            }
            if let Some(body) = arm.body() {
                self.expr(body);
            }
        }
        for arm in expr.restart_arms() {
            if let Some(report) = arm.report().and_then(|r| r.value()) {
                self.expr(report);
            }
            if let Some(guard) = arm.guard().and_then(|g| g.condition()) {
                self.expr(guard);
            }
            if let Some(body) = arm.body() {
                self.expr(body);
            }
        }
        if let Some(finally) = expr.finally_body() {
            self.object(finally, true);
        }
    }

    fn object(&mut self, object: Object<'_>, control: bool) {
        let mut seen_params = false;
        let mut seen_body = false;
        let mut names: HashMap<String, SlotUsage> = HashMap::new();
        let mut indices: HashMap<u32, SlotUsage> = HashMap::new();

        for entry in object.entries() {
            match entry {
                ObjectEntry::Slot(slot) => {
                    if control {
                        self.error(
                            slot.syntax().text_range(),
                            "slots are not allowed in control bodies",
                        );
                    }
                    if seen_params {
                        self.error(slot.syntax().text_range(), "slots must precede parameters");
                    }
                    if seen_body {
                        self.error(slot.syntax().text_range(), "slots must precede the body");
                    }
                    self.slot_entry(slot, &mut names, &mut indices);
                }
                ObjectEntry::Params(params) => {
                    if seen_params {
                        self.error(params.syntax().text_range(), "duplicate parameter list");
                    }
                    if seen_body {
                        self.error(
                            params.syntax().text_range(),
                            "parameters must precede the body",
                        );
                    }
                    seen_params = true;
                }
                ObjectEntry::Let(statement) => {
                    seen_body = true;
                    self.let_statement(statement);
                }
                ObjectEntry::Use(statement) => {
                    seen_body = true;
                    self.use_statement(statement);
                }
                ObjectEntry::Expr(statement) => {
                    seen_body = true;
                    if let Some(expr) = statement.expr() {
                        self.expr(expr);
                    }
                }
            }
        }
    }

    fn slot_entry(
        &mut self,
        entry: SlotEntry<'_>,
        names: &mut HashMap<String, SlotUsage>,
        indices: &mut HashMap<u32, SlotUsage>,
    ) {
        match entry {
            SlotEntry::Slot(slot) => self.slot(slot, names, indices),
        }
    }

    fn slot(
        &mut self,
        slot: Slot<'_>,
        names: &mut HashMap<String, SlotUsage>,
        indices: &mut HashMap<u32, SlotUsage>,
    ) {
        let Some(key) = slot.key_text() else {
            self.error(slot.syntax().text_range(), "slot has no key");
            return;
        };
        let range = slot.syntax().text_range();
        let Some(kind) = slot.kind() else {
            let usage = names.entry(key.to_string()).or_default();
            usage.data += 1;
            if usage.data > 1 {
                self.error(range, format!("duplicate slot `{key}`"));
            }
            if usage.getter + usage.setter > 0 {
                self.error(range, format!("slot `{key}` conflicts with an accessor"));
            }
            if let Some(value) = slot.value() {
                self.expr(value);
            }
            return;
        };
        match kind {
            SlotKind::Named | SlotKind::Quoted => {
                let usage = names.entry(key.to_string()).or_default();
                usage.data += 1;
                if usage.data > 1 {
                    self.error(range, format!("duplicate slot `{key}`"));
                }
                if usage.getter + usage.setter > 0 {
                    self.error(range, format!("slot `{key}` conflicts with an accessor"));
                }
            }
            SlotKind::Parent => {
                let usage = names.entry(key.to_string()).or_default();
                usage.parent += 1;
                if usage.parent > 1 {
                    self.error(range, format!("duplicate parent slot `{key}`"));
                }
            }
            SlotKind::Getter | SlotKind::Setter => {
                let usage = names.entry(key.to_string()).or_default();
                if usage.data > 0 {
                    self.error(range, format!("accessor `{key}` conflicts with a slot"));
                }
                match kind {
                    SlotKind::Getter => usage.getter += 1,
                    SlotKind::Setter => usage.setter += 1,
                    _ => {}
                }
                if usage.getter > 1 {
                    self.error(range, format!("duplicate getter `{key}`"));
                }
                if usage.setter > 1 {
                    self.error(range, format!("duplicate setter `{key}`"));
                }
            }
            SlotKind::Numeric => match key.parse::<u32>() {
                Ok(index) => {
                    let usage = indices.entry(index).or_default();
                    usage.data += 1;
                    if usage.data > 1 {
                        self.error(range, format!("duplicate numeric slot `{key}`"));
                    }
                }
                Err(_) => self.error(range, format!("invalid numeric slot key `{key}`")),
            },
        }
        if let Some(value) = slot.value() {
            self.expr(value);
        }
    }
}
