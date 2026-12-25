use crate::SyntaxKind::{self, *};
use crate::ops::{AssignOp, BinaryOp, UnaryOp};
pub use crate::{AstChildren, AstNode};

use crate::{Child, SyntaxElement, SyntaxNode, SyntaxToken, Tree};

macro_rules! ast_node {
    ($name:ident, $kind:ident) => {
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct $name<'a> {
            syntax: SyntaxNode<'a>,
        }

        impl<'a> AstNode<'a> for $name<'a> {
            fn can_cast(kind: SyntaxKind) -> bool {
                kind == SyntaxKind::$kind
            }

            fn cast(node: SyntaxNode<'a>) -> Option<Self> {
                Self::can_cast(node.kind()).then_some(Self { syntax: node })
            }

            fn syntax(&self) -> SyntaxNode<'a> {
                self.syntax
            }
        }
    };
}

macro_rules! ast_enum {
    ($name:ident { $($variant:ident($node:ident)),* $(,)? }) => {
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub enum $name<'a> {
            $($variant($node<'a>)),*
        }

        impl<'a> AstNode<'a> for $name<'a> {
            fn can_cast(kind: SyntaxKind) -> bool {
                $($node::can_cast(kind))||*
            }

            fn cast(node: SyntaxNode<'a>) -> Option<Self> {
                $(
                    if $node::can_cast(node.kind()) {
                        return $node::cast(node).map($name::$variant);
                    }
                )*
                None
            }

            fn syntax(&self) -> SyntaxNode<'a> {
                match self {
                    $(Self::$variant(node) => node.syntax()),*
                }
            }
        }
    };
}

ast_node!(Script, Script);
ast_node!(ExprStmt, ExprStmt);
ast_node!(LetStmt, LetStmt);
ast_node!(UseStmt, UseStmt);
ast_node!(PatternName, PatternName);
ast_node!(PatternArray, PatternArray);
ast_node!(PatternTuple, PatternTuple);
ast_node!(PatternParen, PatternParen);
ast_node!(PatternAlias, PatternAlias);
ast_node!(PatternLiteral, PatternLiteral);
ast_node!(PatternWildcard, PatternWildcard);
ast_node!(PatternObject, PatternObject);
ast_node!(PatternOr, PatternOr);
ast_node!(PatternValue, PatternValue);
ast_node!(PatternAtom, PatternAtom);
ast_node!(BitString, BitString);
ast_node!(BitStringSegment, BitStringSegment);
ast_node!(PatternBitString, PatternBitString);
ast_node!(PatternBitStringSegment, PatternBitStringSegment);
ast_node!(AtomLiteral, AtomLiteral);
ast_node!(PatternField, PatternField);
ast_node!(PatternType, PatternType);
ast_node!(MatchExpr, MatchExpr);
ast_node!(MatchArm, MatchArm);
ast_node!(ReceiveExpr, ReceiveExpr);
ast_node!(ReceiveAfter, ReceiveAfter);
ast_node!(Object, Object);
ast_node!(Slot, Slot);
ast_node!(ParamList, ParamList);
ast_node!(ArgList, ArgList);
ast_node!(Array, Array);
ast_node!(Tuple, Tuple);
ast_node!(GetExpr, Get);
ast_node!(IndexExpr, Index);
ast_node!(SendExpr, Send);
ast_node!(CallExpr, Call);
ast_node!(AssignExpr, AssignExpr);
ast_node!(UnaryExpr, Unary);
ast_node!(BinaryExpr, Binary);
ast_node!(ReturnStmt, ReturnStmt);
ast_node!(BreakStmt, BreakStmt);
ast_node!(ContinueStmt, ContinueStmt);
ast_node!(SignalExpr, SignalExpr);
ast_node!(TryExpr, TryExpr);
ast_node!(TryHandlerClause, TryHandlerClause);
ast_node!(TrySignalArm, TrySignalArm);
ast_node!(TryCatchArm, TryCatchArm);
ast_node!(TryRestartClause, TryRestartClause);
ast_node!(RestartArm, RestartArm);
ast_node!(RestartReport, RestartReport);
ast_node!(RestartGuard, RestartGuard);
ast_node!(TryFinallyClause, TryFinallyClause);
ast_node!(IfExpr, IfExpr);
ast_node!(WhileExpr, WhileExpr);
ast_node!(ForExpr, ForExpr);
ast_node!(Paren, Paren);
ast_node!(Atom, Atom);

ast_enum!(Expr {
    Atom(Atom),
    Paren(Paren),
    Object(Object),
    Array(Array),
    Tuple(Tuple),
    If(IfExpr),
    While(WhileExpr),
    For(ForExpr),
    Try(TryExpr),
    Signal(SignalExpr),
    Return(ReturnStmt),
    Break(BreakStmt),
    Continue(ContinueStmt),
    Unary(UnaryExpr),
    Binary(BinaryExpr),
    Assign(AssignExpr),
    Get(GetExpr),
    Index(IndexExpr),
    Send(SendExpr),
    Call(CallExpr),
    Match(MatchExpr),
    Receive(ReceiveExpr),
    AtomLiteral(AtomLiteral),
    BitString(BitString),
});

ast_enum!(Stmt {
    Let(LetStmt),
    Use(UseStmt),
    Expr(ExprStmt),
});

ast_enum!(Pattern {
    Name(PatternName),
    Array(PatternArray),
    Tuple(PatternTuple),
    Paren(PatternParen),
    Alias(PatternAlias),
    Literal(PatternLiteral),
    Wildcard(PatternWildcard),
    Object(PatternObject),
    Or(PatternOr),
    Value(PatternValue),
    Atom(PatternAtom),
    Type(PatternType),
    BitString(PatternBitString),
});

ast_enum!(SlotEntry {
    Slot(Slot),
});

ast_enum!(ObjectEntry {
    Slot(SlotEntry),
    Params(ParamList),
    Let(LetStmt),
    Use(UseStmt),
    Expr(ExprStmt),
});

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlotKind {
    Named,
    Parent,
    Getter,
    Setter,
    Numeric,
    Quoted,
}

impl SlotKind {
    /// Canonical marker between the key and the value.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Named | Self::Numeric | Self::Quoted => ":",
            Self::Parent => "*:",
            Self::Getter => ">>:",
            Self::Setter => "<<:",
        }
    }
}

impl Tree {
    pub fn script(&self) -> Script<'_> {
        Script::cast(self.root()).expect("syntax root is Script")
    }
}

impl<'a> Script<'a> {
    pub fn statements(self) -> AstChildren<'a, Stmt<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> PatternName<'a> {
    pub fn name(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }
}

impl<'a> PatternLiteral<'a> {
    pub fn token(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }
}

impl<'a> PatternWildcard<'a> {
    pub fn token(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }
}

impl<'a> PatternObject<'a> {
    pub fn fields(self) -> AstChildren<'a, PatternField<'a>> {
        self.syntax.children_as()
    }

    pub fn has_rest(self) -> bool {
        self.syntax.tokens().any(|token| token.kind() == Ellipsis)
    }
}

impl<'a> PatternOr<'a> {
    pub fn alternatives(self) -> AstChildren<'a, Pattern<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> PatternValue<'a> {
    pub fn segments(self) -> impl Iterator<Item = SyntaxToken<'a>> + 'a {
        self.syntax.tokens().filter(|token| token.kind().is_name())
    }
}

impl<'a> PatternAtom<'a> {
    pub fn name(self) -> Option<SyntaxToken<'a>> {
        self.syntax
            .tokens()
            .find(|token| !matches!(token.kind(), Colon))
    }
}

impl<'a> AtomLiteral<'a> {
    pub fn name(self) -> Option<SyntaxToken<'a>> {
        self.syntax
            .tokens()
            .find(|token| !matches!(token.kind(), Colon))
    }
}

impl<'a> PatternField<'a> {
    pub fn key(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }

    pub fn is_self(self) -> bool {
        self.key()
            .is_some_and(|token| token.kind() == SyntaxKind::SelfKw)
    }

    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }

    pub fn alias(self) -> Option<SyntaxToken<'a>> {
        let mut tokens = Tokens::new(self.syntax);
        while let Some(token) = tokens.next_token() {
            if token.kind() == As {
                return tokens.next_token().filter(|token| token.kind().is_name());
            }
        }
        None
    }
}

impl<'a> PatternType<'a> {
    pub fn type_name(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }

    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> MatchExpr<'a> {
    pub fn scrutinee(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn arms(self) -> AstChildren<'a, MatchArm<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> ReceiveExpr<'a> {
    pub fn arms(self) -> AstChildren<'a, MatchArm<'a>> {
        self.syntax.children_as()
    }

    pub fn after(self) -> Option<ReceiveAfter<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> ReceiveAfter<'a> {
    pub fn timeout(self) -> Option<Expr<'a>> {
        self.syntax.children_as::<Expr<'a>>().next()
    }

    pub fn body(self) -> Option<Expr<'a>> {
        let mut exprs = self.syntax.children_as::<Expr<'a>>();
        let _timeout = exprs.next()?;
        exprs.next()
    }
}

impl<'a> MatchArm<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }

    pub fn guard(self) -> Option<Expr<'a>> {
        let mut exprs = self.syntax.children_as::<Expr<'a>>();
        let first = exprs.next()?;
        exprs.next().map(|_| first)
    }

    pub fn body(self) -> Option<Expr<'a>> {
        self.syntax.children_as::<Expr<'a>>().next_back()
    }
}

impl<'a> PatternAlias<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }

    pub fn alias(self) -> Option<SyntaxToken<'a>> {
        let mut tokens = Tokens::new(self.syntax);
        while let Some(token) = tokens.next_token() {
            if token.kind() == As {
                return tokens.next_token().filter(|token| token.kind().is_name());
            }
        }
        None
    }
}

impl<'a> PatternArray<'a> {
    pub fn elements(self) -> AstChildren<'a, Pattern<'a>> {
        self.syntax.children_as()
    }

    /// The name after `...`.
    pub fn rest(self) -> Option<SyntaxToken<'a>> {
        let mut tokens = Tokens::new(self.syntax);
        while let Some(token) = tokens.next_token() {
            if token.kind() == Ellipsis {
                return tokens.next_token().filter(|token| token.kind().is_name());
            }
        }
        None
    }
}

impl<'a> PatternTuple<'a> {
    pub fn elements(self) -> AstChildren<'a, Pattern<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> PatternParen<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> Tuple<'a> {
    pub fn elements(self) -> AstChildren<'a, Expr<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> Object<'a> {
    pub fn params(self) -> Option<ParamList<'a>> {
        self.syntax.child_as()
    }

    pub fn entries(self) -> AstChildren<'a, ObjectEntry<'a>> {
        self.syntax.children_as()
    }

    pub fn slots(self) -> AstChildren<'a, SlotEntry<'a>> {
        self.syntax.children_as()
    }

    pub fn statements(self) -> AstChildren<'a, Stmt<'a>> {
        self.syntax.children_as()
    }

    pub fn has_slots(self) -> bool {
        self.slots().next().is_some()
    }

    pub fn is_callable(self) -> bool {
        self.params().is_some() || self.statements().next().is_some()
    }

    /// The final expression in the body, if any.
    pub fn tail(self) -> Option<Expr<'a>> {
        self.statements()
            .filter_map(|statement| match statement {
                Stmt::Expr(statement) => statement.expr(),
                _ => None,
            })
            .next_back()
    }
}

impl<'a> Slot<'a> {
    pub fn key(self) -> Option<SyntaxToken<'a>> {
        let token = Tokens::new(self.syntax).next_token()?;
        (token.kind().is_name() || matches!(token.kind(), Number | QuotedName)).then_some(token)
    }

    pub fn kind(self) -> Option<SlotKind> {
        let mut tokens = Tokens::new(self.syntax);
        let key = tokens.next_token()?;
        let marker = tokens.next_token()?;
        Some(match marker.kind() {
            GtGt => SlotKind::Getter,
            LtLt => SlotKind::Setter,
            Star => SlotKind::Parent,
            Colon => match key.kind() {
                Number => SlotKind::Numeric,
                QuotedName => SlotKind::Quoted,
                _ if key.kind().is_name() => SlotKind::Named,
                _ => return None,
            },
            _ => return None,
        })
    }

    /// Property name without the backticks of a quoted key.
    pub fn key_text(self) -> Option<&'a str> {
        let token = self.key()?;
        Some(match token.kind() {
            QuotedName => token
                .text()
                .strip_prefix('`')
                .and_then(|text| text.strip_suffix('`'))
                .unwrap_or(token.text()),
            _ => token.text(),
        })
    }

    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> SlotEntry<'a> {
    pub fn single(self) -> Option<Slot<'a>> {
        match self {
            Self::Slot(slot) => Some(slot),
        }
    }

    pub fn value(self) -> Option<Expr<'a>> {
        match self {
            Self::Slot(slot) => slot.value(),
        }
    }
}

impl<'a> ParamList<'a> {
    pub fn params(self) -> Params<'a> {
        Params {
            tokens: Tokens::new(self.syntax),
            done: false,
            started: false,
        }
    }

    /// The name after `...`.
    pub fn rest(self) -> Option<SyntaxToken<'a>> {
        let mut tokens = Tokens::new(self.syntax);
        while let Some(token) = tokens.next_token() {
            if token.kind() == Ellipsis {
                return tokens.next_token().filter(|token| token.kind().is_name());
            }
        }
        None
    }
}

impl<'a> ArgList<'a> {
    pub fn args(self) -> AstChildren<'a, Expr<'a>> {
        self.syntax.children_as()
    }

    pub fn items(self) -> Vec<(bool, Expr<'a>)> {
        let mut out = Vec::new();
        let mut spread = false;
        for child in self.syntax.children_with_tokens() {
            match child {
                SyntaxElement::Token(token) if token.kind() == Ellipsis => spread = true,
                SyntaxElement::Token(token) if token.kind() == Comma => spread = false,
                SyntaxElement::Node(node) => {
                    if let Some(expr) = Expr::cast(node) {
                        out.push((spread, expr));
                        spread = false;
                    }
                }
                SyntaxElement::Token(_) => {}
            }
        }
        out
    }
}

impl<'a> Array<'a> {
    pub fn elements(self) -> AstChildren<'a, Expr<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> GetExpr<'a> {
    pub fn receiver(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn name(self) -> Option<SyntaxToken<'a>> {
        self.syntax.tokens().find(|token| token.kind().is_name())
    }
}

impl<'a> IndexExpr<'a> {
    pub fn receiver(self) -> Option<Expr<'a>> {
        self.syntax.children_as().next()
    }

    /// The expression inside `[...]`; `None` for the `.number` form.
    pub fn index(self) -> Option<Expr<'a>> {
        self.syntax.children_as().nth(1)
    }

    pub fn number(self) -> Option<SyntaxToken<'a>> {
        self.syntax.tokens().find(|token| token.kind() == Number)
    }
}

impl<'a> SendExpr<'a> {
    pub fn receiver(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn name(self) -> Option<SyntaxToken<'a>> {
        self.syntax.tokens().find(|token| token.kind().is_name())
    }

    pub fn args(self) -> Option<ArgList<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> CallExpr<'a> {
    pub fn receiver(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn args(self) -> Option<ArgList<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> AssignExpr<'a> {
    pub fn place(self) -> Option<Expr<'a>> {
        self.syntax.children_as().next()
    }

    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.children_as().nth(1)
    }

    pub fn op(self) -> Option<AssignOp> {
        self.syntax
            .tokens()
            .find_map(|token| AssignOp::from_kind(token.kind()))
    }
}

impl<'a> UnaryExpr<'a> {
    pub fn op(self) -> Option<UnaryOp> {
        Tokens::new(self.syntax)
            .next_token()
            .and_then(|token| UnaryOp::from_kind(token.kind()))
    }

    pub fn operand(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> BinaryExpr<'a> {
    pub fn lhs(self) -> Option<Expr<'a>> {
        self.syntax.children_as().next()
    }

    pub fn rhs(self) -> Option<Expr<'a>> {
        self.syntax.children_as().nth(1)
    }

    pub fn op(self) -> Option<BinaryOp> {
        self.syntax
            .tokens()
            .find_map(|token| BinaryOp::from_kind(token.kind()))
    }
}

impl<'a> ReturnStmt<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> BreakStmt<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> ContinueStmt<'a> {}

ast_enum!(TryArm {
    Signal(TrySignalArm),
    Catch(TryCatchArm),
});

impl<'a> TryArm<'a> {
    pub fn is_signal(self) -> bool {
        matches!(self, Self::Signal(_))
    }

    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax().child_as()
    }

    pub fn guard(self) -> Option<Expr<'a>> {
        let mut exprs = self.syntax().children_as::<Expr<'a>>();
        let first = exprs.next()?;
        exprs.next().map(|_| first)
    }

    pub fn body(self) -> Option<Expr<'a>> {
        self.syntax().children_as::<Expr<'a>>().next_back()
    }
}

impl<'a> SignalExpr<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> TryHandlerClause<'a> {
    pub fn arms(self) -> AstChildren<'a, TryArm<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> TryRestartClause<'a> {
    pub fn arms(self) -> AstChildren<'a, RestartArm<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> RestartReport<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn string_literal(self) -> Option<SyntaxToken<'a>> {
        let Expr::Atom(atom) = self.value()? else {
            return None;
        };
        let token = atom.token()?;
        (token.kind() == SyntaxKind::String).then_some(token)
    }
}

impl<'a> RestartGuard<'a> {
    pub fn condition(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> RestartArm<'a> {
    pub fn name(self) -> Option<AtomLiteral<'a>> {
        self.syntax.child_as()
    }

    pub fn params(self) -> Option<ParamList<'a>> {
        self.syntax.child_as()
    }

    pub fn report(self) -> Option<RestartReport<'a>> {
        self.syntax.child_as()
    }

    pub fn guard(self) -> Option<RestartGuard<'a>> {
        self.syntax.child_as()
    }

    pub fn body(self) -> Option<Expr<'a>> {
        self.syntax.children_as::<Expr<'a>>().next_back()
    }
}

impl<'a> TryFinallyClause<'a> {
    pub fn body(self) -> Option<Object<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> TryExpr<'a> {
    pub fn body_block(self) -> Option<Object<'a>> {
        self.syntax.child_nodes().next().and_then(Object::cast)
    }

    pub fn body(self) -> Option<Expr<'a>> {
        self.syntax.child_nodes().next().and_then(Expr::cast)
    }

    pub fn handler_clauses(self) -> AstChildren<'a, TryHandlerClause<'a>> {
        self.syntax.children_as()
    }

    pub fn handler_arms(self) -> impl Iterator<Item = TryArm<'a>> + 'a {
        self.handler_clauses().flat_map(TryHandlerClause::arms)
    }

    pub fn restart_clauses(self) -> AstChildren<'a, TryRestartClause<'a>> {
        self.syntax.children_as()
    }

    pub fn restart_arms(self) -> impl Iterator<Item = RestartArm<'a>> + 'a {
        self.restart_clauses().flat_map(TryRestartClause::arms)
    }

    pub fn finally_clause(self) -> Option<TryFinallyClause<'a>> {
        self.syntax.child_as()
    }

    pub fn finally_body(self) -> Option<Object<'a>> {
        self.finally_clause().and_then(TryFinallyClause::body)
    }

    pub fn is_unconditional_catch(self) -> bool {
        let mut arms = self.handler_arms();
        let Some(arm) = arms.next() else {
            return false;
        };
        if arms.next().is_some() || arm.is_signal() || arm.guard().is_some() {
            return false;
        }
        matches!(
            arm.pattern(),
            None | Some(Pattern::Name(_) | Pattern::Wildcard(_))
        )
    }
}

impl<'a> IfExpr<'a> {
    pub fn condition(self) -> Option<Expr<'a>> {
        self.syntax.child_nodes().next().and_then(Expr::cast)
    }

    pub fn then_branch(self) -> Option<Object<'a>> {
        self.syntax.child_nodes().nth(1).and_then(Object::cast)
    }

    /// An `Object` or a chained `IfExpr`.
    pub fn else_branch(self) -> Option<Expr<'a>> {
        self.syntax.child_nodes().nth(2).and_then(Expr::cast)
    }
}

impl<'a> WhileExpr<'a> {
    pub fn condition(self) -> Option<Expr<'a>> {
        self.syntax.child_nodes().next().and_then(Expr::cast)
    }

    pub fn body(self) -> Option<Object<'a>> {
        self.syntax.child_nodes().nth(1).and_then(Object::cast)
    }
}

impl<'a> ForExpr<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_nodes().next().and_then(Pattern::cast)
    }

    pub fn iterable(self) -> Option<Expr<'a>> {
        self.syntax.child_nodes().nth(1).and_then(Expr::cast)
    }

    pub fn body(self) -> Option<Object<'a>> {
        self.syntax.child_nodes().nth(2).and_then(Object::cast)
    }
}

impl<'a> Paren<'a> {
    pub fn expr(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> Atom<'a> {
    pub fn token(self) -> Option<SyntaxToken<'a>> {
        Tokens::new(self.syntax).next_token()
    }
}

impl<'a> ExprStmt<'a> {
    pub fn expr(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }
}

impl<'a> LetStmt<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.child_as()
    }

    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn is_recursive(self) -> bool {
        self.syntax.child_token_of_kind(LetStar).is_some()
    }
}

impl<'a> UseStmt<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.child_as()
    }

    pub fn selection(self) -> Option<PatternObject<'a>> {
        self.syntax.child_as()
    }

    pub fn alias(self) -> Option<SyntaxToken<'a>> {
        let mut tokens = Tokens::new(self.syntax);
        while let Some(token) = tokens.next_token() {
            if token.kind() == As {
                return tokens.next_token().filter(|token| token.kind().is_name());
            }
        }
        None
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Field<'a> {
    pub name: SyntaxToken<'a>,
    pub alias: Option<SyntaxToken<'a>>,
}

pub struct Fields<'a> {
    tokens: Tokens<'a>,
}

impl<'a> Iterator for Fields<'a> {
    type Item = Field<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let token = self.tokens.next_token()?;
            match token.kind() {
                LParen | Comma => continue,
                RParen => return None,
                _ if token.kind().is_name() => {
                    let alias = if self.tokens.peek_kind() == Some(As) {
                        self.tokens.next_token();
                        self.tokens.next_token()
                    } else {
                        None
                    };
                    return Some(Field { name: token, alias });
                }
                _ => return None,
            }
        }
    }
}

/// Parameter names; stops at the closing `|` and before `...name`.
pub struct Params<'a> {
    tokens: Tokens<'a>,
    done: bool,
    started: bool,
}

impl<'a> Iterator for Params<'a> {
    type Item = SyntaxToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let token = self.tokens.next_token()?;
            match token.kind() {
                Pipe if !self.started => {
                    self.started = true;
                }
                Pipe | Ellipsis => {
                    self.done = true;
                    return None;
                }
                _ if token.kind().is_name() => return Some(token),
                _ => {}
            }
        }
    }
}

#[derive(Clone)]
struct Tokens<'a> {
    tree: &'a Tree,
    iter: std::slice::Iter<'a, Child>,
}

impl<'a> Tokens<'a> {
    fn new(node: SyntaxNode<'a>) -> Self {
        Self {
            tree: node.tree(),
            iter: node.tree().children(node.id()).iter(),
        }
    }

    fn next_token(&mut self) -> Option<SyntaxToken<'a>> {
        for child in self.iter.by_ref() {
            if let Child::Token(id) = *child {
                let token = SyntaxToken::new(self.tree, id);
                if !token.kind().is_trivia() {
                    return Some(token);
                }
            }
        }
        None
    }

    fn peek_kind(&self) -> Option<SyntaxKind> {
        self.clone().next_token().map(|token| token.kind())
    }
}

impl<'a> BitString<'a> {
    pub fn segments(self) -> AstChildren<'a, BitStringSegment<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> BitStringSegment<'a> {
    pub fn value(self) -> Option<Expr<'a>> {
        self.syntax.children_as().next()
    }

    pub fn size(self) -> Option<Expr<'a>> {
        self.syntax.children_as().nth(1)
    }

    pub fn type_tokens(self) -> Vec<SyntaxToken<'a>> {
        let mut out = Vec::new();
        let mut tokens = Tokens::new(self.syntax);
        let mut in_type = false;
        while let Some(token) = tokens.next_token() {
            if token.kind() == Slash {
                in_type = true;
            } else if in_type {
                out.push(token);
            }
        }
        out
    }
}

impl<'a> PatternBitString<'a> {
    pub fn segments(self) -> AstChildren<'a, PatternBitStringSegment<'a>> {
        self.syntax.children_as()
    }
}

impl<'a> PatternBitStringSegment<'a> {
    pub fn pattern(self) -> Option<Pattern<'a>> {
        self.syntax.children_as().next()
    }

    pub fn size(self) -> Option<Expr<'a>> {
        self.syntax.children_as().next()
    }

    pub fn type_tokens(self) -> Vec<SyntaxToken<'a>> {
        let mut out = Vec::new();
        let mut tokens = Tokens::new(self.syntax);
        let mut in_type = false;
        while let Some(token) = tokens.next_token() {
            if token.kind() == Slash {
                in_type = true;
            } else if in_type {
                out.push(token);
            }
        }
        out
    }
}
