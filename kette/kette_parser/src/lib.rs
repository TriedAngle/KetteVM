mod scanner;

use std::sync::Arc;

use kette_syntax::SyntaxKind::{self, *};
use kette_syntax::name::NameId;
use kette_syntax::ops::{AssignOp, BinaryOp};
use kette_syntax::{Builder, NodeId, TextRange, Tree};
use scanner::{Lexeme, scan};

#[derive(Clone, Debug)]
pub struct ParseError {
    pub range: TextRange,
    pub message: std::string::String,
}

pub struct Parse {
    pub tree: Tree,
    pub errors: Vec<ParseError>,
}

#[derive(Clone, Copy)]
struct Sig {
    kind: SyntaxKind,
    range: TextRange,
    after_newline: bool,
    name: Option<NameId>,
}

struct Parser<'a> {
    source: &'a str,
    lexemes: Vec<Lexeme>,
    sig: Vec<usize>,
    pos: usize,
    emitted: usize,
    builder: Builder,
    last_end: u32,
    errors: Vec<ParseError>,
}

pub fn parse(source: &str) -> Parse {
    let (lexemes, names, lex_errors) = scan(source);
    let mut parser = Parser::new(source, lexemes);
    parser.builder.set_names(Arc::new(names));
    parser.errors.extend(lex_errors);
    parser.parse_script();
    let tree = parser.builder.finish();
    let mut errors = parser.errors;
    errors.sort_by_key(|error| error.range.start);
    errors.dedup_by(|a, b| a.range == b.range && a.message == b.message);
    errors.truncate(64);
    Parse { tree, errors }
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, lexemes: Vec<Lexeme>) -> Self {
        let sig = lexemes
            .iter()
            .enumerate()
            .filter_map(|(index, lexeme)| (!lexeme.trivia).then_some(index))
            .collect();
        Self {
            source,
            lexemes,
            sig,
            pos: 0,
            emitted: 0,
            builder: Builder::new(Arc::from(source)),
            last_end: 0,
            errors: Vec::new(),
        }
    }

    fn parse_script(&mut self) {
        self.builder.start_node(Script, 0);
        self.flush_trivia();
        loop {
            let token = self.peek();
            if token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Semicolon {
                self.bump();
                continue;
            }
            let depth = self.builder.depth();
            if self.parse_statement().is_err() {
                self.builder.close_to(depth);
                self.recover_statement();
                continue;
            }
            let next = self.peek();
            if next.kind == Semicolon {
                self.bump();
            } else if next.kind != SyntaxKind::Eof && !next.after_newline {
                self.record_error(next.range, "expected `;` or a newline");
                self.recover_statement();
            }
        }
        self.flush_trivia();
        self.builder.finish_node(self.source.len() as u32);
    }

    fn peek(&self) -> Sig {
        self.sig_at(0)
    }

    /// The next two lookahead tokens.
    fn peek2(&self) -> (Sig, Sig) {
        (self.sig_at(1), self.sig_at(2))
    }

    fn sig_at(&self, offset: usize) -> Sig {
        match self.sig.get(self.pos + offset).copied() {
            Some(index) => {
                let lexeme = self.lexemes[index];
                Sig {
                    kind: lexeme.kind,
                    range: lexeme.range,
                    after_newline: lexeme.after_newline,
                    name: lexeme.name,
                }
            }
            None => Sig {
                kind: SyntaxKind::Eof,
                range: TextRange::empty(self.source.len() as u32),
                after_newline: false,
                name: None,
            },
        }
    }

    fn bump(&mut self) -> Sig {
        let sig = self.peek();
        self.flush_trivia();
        if sig.kind != SyntaxKind::Eof {
            self.builder.token_named(sig.kind, sig.range, sig.name);
        }
        let index = self.sig[self.pos];
        self.emitted = index + 1;
        self.pos += 1;
        self.last_end = sig.range.end;
        sig
    }

    fn flush_trivia(&mut self) {
        let end = self
            .sig
            .get(self.pos)
            .copied()
            .unwrap_or(self.lexemes.len());
        while self.emitted < end {
            let lexeme = self.lexemes[self.emitted];
            if lexeme.trivia {
                self.builder
                    .token_named(lexeme.kind, lexeme.range, lexeme.name);
            }
            self.emitted += 1;
        }
    }

    fn start(&mut self, kind: SyntaxKind) -> NodeId {
        self.flush_trivia();
        let start = self.peek().range.start;
        self.builder.start_node(kind, start)
    }

    fn finish(&mut self) -> NodeId {
        self.builder.finish_node(self.last_end)
    }

    fn expect(&mut self, kind: SyntaxKind) -> Result<Sig, ()> {
        let token = self.peek();
        if token.kind == kind {
            Ok(self.bump())
        } else {
            self.flush_trivia();
            let at = token.range.start;
            self.builder.missing_token(kind, at);
            self.record_error(
                TextRange::empty(at),
                format!("expected {:?}, found {:?}", kind, token.kind),
            );
            Err(())
        }
    }

    fn expect_name(&mut self) -> Result<Sig, ()> {
        let token = self.peek();
        if token.kind.is_name() {
            Ok(self.bump())
        } else {
            self.flush_trivia();
            let at = token.range.start;
            self.builder.missing_token(Ident, at);
            self.record_error(
                TextRange::empty(at),
                format!("expected a name, found {:?}", token.kind),
            );
            Err(())
        }
    }

    fn record_error(&mut self, range: TextRange, message: impl Into<std::string::String>) {
        if self.errors.len() < 64 {
            self.errors.push(ParseError {
                range,
                message: message.into(),
            });
        }
    }

    fn fail<T>(
        &mut self,
        range: TextRange,
        message: impl Into<std::string::String>,
    ) -> Result<T, ()> {
        self.record_error(range, message);
        Err(())
    }

    fn recover_statement(&mut self) {
        self.start(ErrorNode);
        let start = self.pos;
        let mut depth = 0u32;
        loop {
            let token = self.peek();
            match token.kind {
                SyntaxKind::Eof => break,
                RBrace if depth == 0 => break,
                Semicolon if depth == 0 => {
                    self.bump();
                    break;
                }
                LBrace | LParen | LBracket => {
                    depth += 1;
                    self.bump();
                }
                RBrace | RParen | RBracket => {
                    depth = depth.saturating_sub(1);
                    self.bump();
                }
                _ if depth == 0 && token.after_newline => break,
                _ => {
                    self.bump();
                }
            }
        }
        if self.pos == start && self.peek().kind != SyntaxKind::Eof {
            self.bump();
        }
        self.finish();
    }

    fn recover_entry(&mut self) {
        self.start(ErrorNode);
        let start = self.pos;
        let mut depth = 0u32;
        loop {
            let token = self.peek();
            match token.kind {
                SyntaxKind::Eof => break,
                RBrace if depth == 0 => break,
                Comma | Semicolon if depth == 0 => {
                    self.bump();
                    break;
                }
                LBrace | LParen | LBracket => {
                    depth += 1;
                    self.bump();
                }
                RBrace | RParen | RBracket => {
                    depth = depth.saturating_sub(1);
                    self.bump();
                }
                _ if depth == 0 && token.after_newline => break,
                _ => {
                    self.bump();
                }
            }
        }
        if self.pos == start && self.peek().kind != SyntaxKind::Eof {
            self.bump();
        }
        self.finish();
    }

    fn parse_statement(&mut self) -> Result<(), ()> {
        let token = self.peek();
        if token.kind == Let || token.kind == LetStar {
            self.parse_let()?;
            return Ok(());
        }
        if token.kind == Use {
            self.parse_use()?;
            return Ok(());
        }
        self.parse_expr_stmt()
    }

    fn parse_expr_stmt(&mut self) -> Result<(), ()> {
        self.start(ExprStmt);
        self.parse_expression()?;
        self.finish();
        Ok(())
    }

    fn parse_let(&mut self) -> Result<NodeId, ()> {
        self.start(LetStmt);
        if self.peek().kind == LetStar {
            self.bump();
        } else {
            self.expect(Let)?;
        }
        self.parse_pattern()?;
        self.expect(Assign)?;
        self.parse_expression()?;
        Ok(self.finish())
    }

    fn parse_use(&mut self) -> Result<NodeId, ()> {
        self.start(UseStmt);
        self.expect(Use)?;
        self.parse_expression()?;
        if self.peek().kind == As && !self.peek().after_newline {
            self.bump();
            self.expect_name()?;
        }
        if self.peek().kind == LBrace && !self.peek().after_newline {
            self.parse_object_pattern()?;
        }
        Ok(self.finish())
    }

    fn parse_bit_string(&mut self) -> Result<NodeId, ()> {
        self.start(BitString);
        self.bump();
        if self.peek().kind == GtGt {
            self.bump();
            return Ok(self.finish());
        }
        loop {
            self.start(BitStringSegment);
            self.parse_bit_operand()?;
            if self.peek().kind == Colon {
                self.bump();
                self.parse_bit_operand()?;
            }
            if self.peek().kind == Slash {
                self.bump();
                self.parse_bit_type_spec()?;
            }
            self.finish();
            match self.peek().kind {
                Comma => {
                    self.bump();
                }
                GtGt => break,
                other => {
                    self.record_error(
                        self.peek().range,
                        format!("expected `,` or `>>` in a bit string, found {other:?}"),
                    );
                    break;
                }
            }
        }
        self.expect(GtGt)?;
        Ok(self.finish())
    }

    fn parse_bit_string_pattern(&mut self) -> Result<NodeId, ()> {
        self.start(PatternBitString);
        self.bump();
        if self.peek().kind == GtGt {
            self.bump();
            return Ok(self.finish());
        }
        loop {
            self.start(PatternBitStringSegment);
            self.parse_bit_pattern_value()?;
            if self.peek().kind == Colon {
                self.bump();
                self.parse_bit_operand()?;
            }
            if self.peek().kind == Slash {
                self.bump();
                self.parse_bit_type_spec()?;
            }
            self.finish();
            match self.peek().kind {
                Comma => {
                    self.bump();
                }
                GtGt => break,
                other => {
                    self.record_error(
                        self.peek().range,
                        format!("expected `,` or `>>` in a bit string pattern, found {other:?}"),
                    );
                    break;
                }
            }
        }
        self.expect(GtGt)?;
        Ok(self.finish())
    }

    fn parse_bit_operand(&mut self) -> Result<NodeId, ()> {
        let token = self.peek();
        if matches!(token.kind, Minus | Bang | TildeTildeTilde) {
            self.start(Unary);
            self.bump();
            self.parse_bit_operand()?;
            Ok(self.finish())
        } else {
            self.parse_postfix()
        }
    }

    fn parse_bit_pattern_value(&mut self) -> Result<NodeId, ()> {
        let token = self.peek();
        match token.kind {
            Ident if &self.source[token.range.start as usize..token.range.end as usize] == "_" => {
                self.start(PatternWildcard);
                self.bump();
                Ok(self.finish())
            }
            Number | String | Character | True | False | Null => {
                self.start(PatternLiteral);
                self.bump();
                Ok(self.finish())
            }
            Minus if self.peek2().0.kind == Number => {
                self.start(PatternLiteral);
                self.bump();
                self.bump();
                Ok(self.finish())
            }
            Ident => {
                self.start(PatternName);
                self.bump();
                Ok(self.finish())
            }
            Colon
                if (self.peek2().0.kind.is_name() || self.peek2().0.kind == String)
                    && token.range.end == self.peek2().0.range.start =>
            {
                self.start(PatternAtom);
                self.bump();
                self.bump();
                Ok(self.finish())
            }
            _ => self.fail(
                token.range,
                format!("expected a bit segment pattern, found {:?}", token.kind),
            ),
        }
    }

    fn parse_bit_type_spec(&mut self) -> Result<(), ()> {
        loop {
            let token = self.expect_name()?;
            let name = &self.source[token.range.start as usize..token.range.end as usize];
            if name == "unit" && self.peek().kind == Colon {
                self.bump();
                self.expect(Number)?;
            }
            if self.peek().kind == Minus {
                self.bump();
                continue;
            }
            return Ok(());
        }
    }

    fn parse_expression(&mut self) -> Result<NodeId, ()> {
        if self.is_signal_expr_start() {
            return self.parse_signal();
        }
        self.parse_assignment()
    }

    fn parse_assignment(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        let lhs = self.parse_binary(1)?;
        let token = self.peek();
        if AssignOp::from_kind(token.kind).is_some() && !token.after_newline {
            self.builder.start_node_at(checkpoint, AssignExpr);
            self.bump();
            self.parse_assignment()?;
            return Ok(self.finish());
        }
        Ok(lhs)
    }

    fn parse_binary(&mut self, min_precedence: u8) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        let mut lhs = self.parse_unary()?;
        loop {
            let token = self.peek();
            if token.after_newline {
                break;
            }
            let precedence = BinaryOp::from_kind(token.kind).map_or(0, BinaryOp::precedence);
            if precedence < min_precedence {
                break;
            }
            self.builder.start_node_at(checkpoint, Binary);
            self.bump();
            if token.kind == PipeGt && self.peek().kind == Match && self.peek2().0.kind == LBrace {
                self.start(MatchExpr);
                self.bump();
                self.parse_match_arms()?;
                self.finish();
            } else {
                self.parse_binary(precedence + 1)?;
            }
            lhs = self.finish();
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<NodeId, ()> {
        let token = self.peek();
        match token.kind {
            Minus | Bang | TildeTildeTilde => {
                self.start(Unary);
                self.bump();
                self.parse_unary()?;
                Ok(self.finish())
            }
            Return => {
                self.start(ReturnStmt);
                self.bump();
                if expression_can_start(self.peek(), false) {
                    self.parse_expression()?;
                }
                Ok(self.finish())
            }
            Break => {
                self.start(BreakStmt);
                self.bump();
                if expression_can_start(self.peek(), false) {
                    self.parse_expression()?;
                }
                Ok(self.finish())
            }
            Continue => {
                self.start(ContinueStmt);
                self.bump();
                Ok(self.finish())
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        let mut expr = self.parse_primary()?;
        loop {
            let token = self.peek();
            match token.kind {
                Period => {
                    let (field, args) = self.peek2();
                    if field.kind == Number {
                        self.builder.start_node_at(checkpoint, Index);
                        self.bump();
                        self.bump();
                        expr = self.finish();
                        continue;
                    }
                    if !field.kind.is_name() {
                        return self.fail(field.range, "expected a name after `.`");
                    }
                    let send = args.kind == LParen && !args.after_newline;
                    self.builder
                        .start_node_at(checkpoint, if send { Send } else { Get });
                    self.bump();
                    self.expect_name()?;
                    if send {
                        self.parse_args()?;
                    }
                    expr = self.finish();
                }
                LParen if !token.after_newline => {
                    self.builder.start_node_at(checkpoint, Call);
                    self.parse_args()?;
                    expr = self.finish();
                }
                LBracket if !token.after_newline => {
                    self.builder.start_node_at(checkpoint, Index);
                    self.bump();
                    self.parse_expression()?;
                    self.expect(RBracket)?;
                    expr = self.finish();
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<NodeId, ()> {
        let token = self.peek();
        match token.kind {
            Ident if self.is_contextual(token, "receive") && self.peek2().0.kind == LBrace => {
                self.parse_receive()
            }
            Ident if self.is_signal_expr_start() => self.parse_signal(),
            Number | String | Character | Ident | True | False | Null | SelfKw | SelfContext => {
                self.start(Atom);
                self.bump();
                Ok(self.finish())
            }
            Colon
                if (self.peek2().0.kind.is_name() || self.peek2().0.kind == String)
                    && token.range.end == self.peek2().0.range.start =>
            {
                self.start(AtomLiteral);
                self.bump();
                self.bump();
                Ok(self.finish())
            }
            LParen => self.parse_paren_or_tuple(),
            LBrace => self.parse_object(),
            LBracket => self.parse_array(),
            LtLt => self.parse_bit_string(),
            Pipe => self.parse_prefixed_function(),
            If => self.parse_if(),
            While => self.parse_while(),
            For => self.parse_for(),
            Try => self.parse_try(),
            Match => self.parse_match(),
            _ => self.fail(
                token.range,
                format!("expected an expression, found {:?}", token.kind),
            ),
        }
    }

    fn is_contextual(&self, token: Sig, word: &str) -> bool {
        token.kind == Ident
            && &self.source[token.range.start as usize..token.range.end as usize] == word
    }

    fn is_signal_expr_start(&self) -> bool {
        let token = self.peek();
        if !self.is_contextual(token, "signal") {
            return false;
        }
        let (next, after_next) = self.peek2();
        if next.after_newline {
            return false;
        }
        if next.kind == Colon {
            return token.range.end < next.range.start
                && (after_next.kind.is_name() || after_next.kind == String)
                && next.range.end == after_next.range.start;
        }
        matches!(
            next.kind,
            Ident
                | Number
                | String
                | Character
                | True
                | False
                | Null
                | SelfKw
                | SelfContext
                | LParen
                | LBracket
                | LBrace
                | LtLt
                | Pipe
                | Minus
                | Bang
                | TildeTildeTilde
                | If
                | While
                | For
                | Try
                | Match
        )
    }

    fn parse_signal(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        self.start(SignalExpr);
        self.bump();
        self.parse_expression()?;
        let sig = self.finish();
        if self.is_contextual(self.peek(), "restart") && self.peek2().0.kind == LBrace {
            self.builder.start_node_at(checkpoint, TryExpr);
            while self.is_contextual(self.peek(), "restart") && self.peek2().0.kind == LBrace {
                self.parse_try_restart_clause()?;
            }
            return Ok(self.finish());
        }
        Ok(sig)
    }

    fn parse_receive(&mut self) -> Result<NodeId, ()> {
        self.start(ReceiveExpr);
        self.bump();
        self.expect(LBrace)?;
        let mut saw_after = false;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Comma || token.kind == Semicolon {
                self.bump();
                continue;
            }
            let is_after = token.kind == Ident
                && &self.source[token.range.start as usize..token.range.end as usize] == "after"
                && !matches!(self.peek2().0.kind, FatArrow | If | Pipe | As);
            if is_after {
                if saw_after {
                    self.record_error(token.range, "receive allows at most one `after` clause");
                }
                saw_after = true;
                self.start(ReceiveAfter);
                self.bump();
                self.parse_expression()?;
                self.expect(FatArrow)?;
                self.parse_expression()?;
                self.finish();
            } else {
                if saw_after {
                    self.record_error(token.range, "`after` must be the last arm in `receive`");
                }
                self.start(MatchArm);
                self.parse_pattern()?;
                if self.peek().kind == If {
                    self.bump();
                    self.parse_expression()?;
                }
                self.expect(FatArrow)?;
                self.parse_expression()?;
                self.finish();
            }
            let next = self.peek();
            if next.kind == RBrace {
                break;
            }
            if next.kind == Comma || next.kind == Semicolon {
                self.bump();
            } else if !next.after_newline {
                self.record_error(next.range, "expected a separator or `}`");
                self.recover_entry();
            }
        }
        self.expect(RBrace)?;
        Ok(self.finish())
    }

    fn parse_match(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        if self.peek2().0.kind == Pipe {
            return self.parse_match_closure();
        }
        self.start(MatchExpr);
        self.bump();
        self.parse_expression()?;
        self.parse_match_arms()?;
        Ok(self.finish())
    }

    fn parse_match_closure(&mut self) -> Result<NodeId, ()> {
        self.bump();
        self.start(Object);
        self.parse_params()?;
        self.start(ExprStmt);
        self.start(MatchExpr);
        self.parse_match_arms()?;
        self.finish();
        self.finish();
        Ok(self.finish())
    }

    fn parse_match_arms(&mut self) -> Result<(), ()> {
        self.expect(LBrace)?;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Comma || token.kind == Semicolon {
                self.bump();
                continue;
            }
            self.start(MatchArm);
            self.parse_pattern()?;
            if self.peek().kind == If {
                self.bump();
                self.parse_expression()?;
            }
            self.expect(FatArrow)?;
            self.parse_expression()?;
            self.finish();
            let next = self.peek();
            if next.kind == RBrace {
                break;
            }
            if next.kind == Comma || next.kind == Semicolon {
                self.bump();
            } else if !next.after_newline {
                self.record_error(next.range, "expected a separator or `}`");
                self.recover_entry();
            }
        }
        self.expect(RBrace)?;
        Ok(())
    }

    fn parse_pattern(&mut self) -> Result<NodeId, ()> {
        let checkpoint = self.builder.checkpoint();
        let pattern = self.parse_pattern_atom()?;
        if self.peek().kind != Pipe {
            return Ok(pattern);
        }
        self.builder.start_node_at(checkpoint, PatternOr);
        while self.peek().kind == Pipe {
            self.bump();
            self.parse_pattern_atom()?;
        }
        Ok(self.finish())
    }

    fn parse_pattern_atom(&mut self) -> Result<NodeId, ()> {
        let checkpoint = self.builder.checkpoint();
        self.flush_trivia();
        let token = self.peek();
        let pattern = match token.kind {
            Ident if &self.source[token.range.start as usize..token.range.end as usize] == "_" => {
                self.start(PatternWildcard);
                self.bump();
                self.finish()
            }
            Ident
                if &self.source[token.range.start as usize..token.range.end as usize]
                    == "undefined" =>
            {
                self.start(PatternLiteral);
                self.bump();
                self.finish()
            }
            Caret => {
                self.start(PatternValue);
                self.bump();
                self.expect_name()?;
                while self.peek().kind == Period {
                    self.bump();
                    self.expect_name()?;
                }
                self.finish()
            }
            kind if kind.is_name() && self.peek2().0.kind == Period => {
                self.start(PatternValue);
                self.bump();
                while self.peek().kind == Period {
                    self.bump();
                    self.expect_name()?;
                }
                self.finish()
            }
            Ident => {
                let next = self.peek2().0;
                if !next.after_newline
                    && matches!(next.kind, Ident | LBrace | LBracket | LParen | LtLt)
                {
                    self.start(PatternType);
                    self.bump();
                    match next.kind {
                        LBrace => {
                            self.parse_object_pattern()?;
                        }
                        LBracket => {
                            self.parse_array_pattern()?;
                        }
                        LParen => {
                            self.parse_paren_or_tuple_pattern()?;
                        }
                        LtLt => {
                            self.parse_bit_string_pattern()?;
                        }
                        Ident => {
                            let is_wild = &self.source
                                [next.range.start as usize..next.range.end as usize]
                                == "_";
                            self.start(if is_wild {
                                PatternWildcard
                            } else {
                                PatternName
                            });
                            self.bump();
                            self.finish();
                        }
                        _ => unreachable!(),
                    }
                    self.finish()
                } else {
                    self.start(PatternName);
                    self.bump();
                    self.finish()
                }
            }
            Minus if self.peek2().0.kind == Number => {
                self.start(PatternLiteral);
                self.bump();
                self.bump();
                self.finish()
            }
            Number | String | Character | True | False | Null => {
                self.start(PatternLiteral);
                self.bump();
                self.finish()
            }
            LBrace => self.parse_object_pattern()?,
            LBracket => self.parse_array_pattern()?,
            LParen => self.parse_paren_or_tuple_pattern()?,
            LtLt => self.parse_bit_string_pattern()?,
            Colon
                if (self.peek2().0.kind.is_name() || self.peek2().0.kind == String)
                    && token.range.end == self.peek2().0.range.start =>
            {
                self.start(PatternAtom);
                self.bump();
                self.bump();
                self.finish()
            }
            kind if kind.is_name() => {
                self.start(PatternName);
                self.bump();
                self.finish()
            }
            _ => {
                return self.fail(
                    token.range,
                    format!("expected a pattern, found {:?}", token.kind),
                );
            }
        };
        if self.peek().kind == As {
            self.builder.start_node_at(checkpoint, PatternAlias);
            self.bump();
            self.expect_name()?;
            return Ok(self.finish());
        }
        Ok(pattern)
    }

    fn parse_object_pattern(&mut self) -> Result<NodeId, ()> {
        self.start(PatternObject);
        self.expect(LBrace)?;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Ellipsis {
                self.bump();
                if self.peek().kind != RBrace {
                    self.record_error(
                        token.range,
                        "object patterns use `...` only as an ignore marker",
                    );
                }
                break;
            }
            self.start(PatternField);
            if !(token.kind.is_name() || token.kind == Number || token.kind == String) {
                self.record_error(token.range, "expected a field key");
                self.recover_entry();
                self.finish();
                continue;
            }
            self.bump();
            if self.peek().kind == Colon {
                self.bump();
                self.parse_pattern()?;
            } else if self.peek().kind == As {
                self.bump();
                self.expect_name()?;
            }
            self.finish();
            let next = self.peek();
            if next.kind == RBrace {
                break;
            }
            if next.kind == Comma {
                self.bump();
            } else if !next.after_newline {
                self.record_error(next.range, "expected a separator or `}`");
                self.recover_entry();
            }
        }
        self.expect(RBrace)?;
        Ok(self.finish())
    }

    fn parse_paren_or_tuple(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        self.bump();
        if self.peek().kind == RParen {
            self.builder.start_node_at(checkpoint, Tuple);
            self.bump();
            return Ok(self.finish());
        }
        self.parse_expression()?;
        if self.peek().kind == Comma {
            self.builder.start_node_at(checkpoint, Tuple);
            while self.peek().kind == Comma {
                self.bump();
                if self.peek().kind == RParen {
                    break;
                }
                self.parse_expression()?;
            }
            self.expect(RParen)?;
            return Ok(self.finish());
        }
        self.builder.start_node_at(checkpoint, Paren);
        self.expect(RParen)?;
        Ok(self.finish())
    }

    fn parse_paren_or_tuple_pattern(&mut self) -> Result<NodeId, ()> {
        self.flush_trivia();
        let checkpoint = self.builder.checkpoint();
        self.bump();
        if self.peek().kind == RParen {
            self.builder.start_node_at(checkpoint, PatternTuple);
            self.bump();
            return Ok(self.finish());
        }
        self.parse_pattern()?;
        if self.peek().kind == Comma {
            self.builder.start_node_at(checkpoint, PatternTuple);
            while self.peek().kind == Comma {
                self.bump();
                if self.peek().kind == RParen {
                    break;
                }
                self.parse_pattern()?;
            }
            self.expect(RParen)?;
            return Ok(self.finish());
        }
        self.builder.start_node_at(checkpoint, PatternParen);
        self.expect(RParen)?;
        Ok(self.finish())
    }

    fn parse_array_pattern(&mut self) -> Result<NodeId, ()> {
        self.start(PatternArray);
        self.expect(LBracket)?;
        loop {
            if self.peek().kind == RBracket {
                break;
            }
            if self.peek().kind == Ellipsis {
                self.bump();
                self.expect_name()?;
                break;
            }
            self.parse_pattern()?;
            if self.peek().kind == Comma {
                self.bump();
            } else {
                break;
            }
        }
        self.expect(RBracket)?;
        Ok(self.finish())
    }

    fn parse_if(&mut self) -> Result<NodeId, ()> {
        self.start(IfExpr);
        self.expect(If)?;
        self.parse_expression()?;
        self.parse_control_body()?;
        if self.peek().kind == Else {
            self.bump();
            if self.peek().kind == If {
                self.parse_if()?;
            } else {
                self.parse_control_body()?;
            }
        }
        Ok(self.finish())
    }

    fn parse_while(&mut self) -> Result<NodeId, ()> {
        self.start(WhileExpr);
        self.expect(While)?;
        self.parse_expression()?;
        self.parse_control_body()?;
        Ok(self.finish())
    }

    fn parse_for(&mut self) -> Result<NodeId, ()> {
        self.start(ForExpr);
        self.expect(For)?;
        self.flush_trivia();
        self.parse_pattern()?;
        self.expect(In)?;
        self.parse_expression()?;
        self.parse_control_body()?;
        Ok(self.finish())
    }

    fn parse_try(&mut self) -> Result<NodeId, ()> {
        self.start(TryExpr);
        self.expect(Try)?;
        if self.peek().kind == LBrace {
            self.parse_control_body()?;
        } else {
            self.parse_expression()?;
        }

        let mut clause_count = 0usize;
        let mut saw_mixed_block = false;
        let mut saw_finally = false;

        loop {
            let token = self.peek();
            let next = self.peek2().0;
            if token.kind == Catch && next.kind == LBrace {
                self.parse_try_handler_clause(Some(TryCatchArm))?;
                clause_count += 1;
            } else if self.is_contextual(token, "on") && next.kind == LBrace {
                self.parse_try_handler_clause(Some(TrySignalArm))?;
                clause_count += 1;
            } else if token.kind == LBrace && clause_count == 0 && !saw_mixed_block {
                self.parse_try_handler_clause(None)?;
                saw_mixed_block = true;
                clause_count += 1;
            } else if self.is_contextual(token, "restart") && next.kind == LBrace {
                self.parse_try_restart_clause()?;
                clause_count += 1;
            } else if self.is_contextual(token, "finally") && next.kind == LBrace && !saw_finally {
                self.start(TryFinallyClause);
                self.bump();
                self.parse_control_body()?;
                self.finish();
                saw_finally = true;
                clause_count += 1;
            } else {
                break;
            }
        }

        if clause_count == 0 {
            let token = self.peek();
            return self.fail(
                token.range,
                "expected catch, on, restart, finally, or handler block after try",
            );
        }
        Ok(self.finish())
    }

    fn parse_try_handler_clause(&mut self, fixed_arm: Option<SyntaxKind>) -> Result<(), ()> {
        self.start(TryHandlerClause);
        if fixed_arm.is_some() {
            self.bump();
        }
        self.expect(LBrace)?;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Comma || token.kind == Semicolon {
                self.bump();
                continue;
            }
            let arm_kind = match fixed_arm {
                Some(kind) => kind,
                None => {
                    if token.kind == Catch {
                        self.bump();
                        TryCatchArm
                    } else if self.is_contextual(token, "on") {
                        self.bump();
                        TrySignalArm
                    } else {
                        return self.fail(
                            token.range,
                            "expected `on` or `catch` prefix for arm in mixed try block",
                        );
                    }
                }
            };
            self.start(arm_kind);
            self.parse_pattern()?;
            if self.peek().kind == If {
                self.bump();
                self.parse_expression()?;
            }
            self.expect(FatArrow)?;
            self.parse_expression()?;
            self.finish();
            let after = self.peek();
            if after.kind == RBrace {
                break;
            }
            if after.kind == Comma || after.kind == Semicolon {
                self.bump();
            } else if !after.after_newline {
                return self.fail(
                    after.range,
                    "expected `,`, `;`, newline, or `}` after try arm",
                );
            }
        }
        self.expect(RBrace)?;
        self.finish();
        Ok(())
    }

    fn parse_try_restart_clause(&mut self) -> Result<(), ()> {
        self.start(TryRestartClause);
        self.bump();
        self.expect(LBrace)?;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Comma || token.kind == Semicolon {
                self.bump();
                continue;
            }
            self.start(RestartArm);
            if self.peek().kind != Colon
                || !(self.peek2().0.kind.is_name() || self.peek2().0.kind == String)
                || self.peek().range.end != self.peek2().0.range.start
            {
                let bad = self.peek();
                return self.fail(bad.range, "expected atom name (e.g. :skip) for restart arm");
            }
            self.start(AtomLiteral);
            self.bump();
            self.bump();
            self.finish();
            if self.peek().kind == Pipe {
                self.parse_params()?;
            }
            if !matches!(self.peek().kind, If | FatArrow | RBrace | SyntaxKind::Eof) {
                self.start(RestartReport);
                self.parse_expression()?;
                self.finish();
            }
            if self.peek().kind == If {
                self.start(RestartGuard);
                self.bump();
                self.parse_expression()?;
                self.finish();
            }
            self.expect(FatArrow)?;
            self.parse_expression()?;
            self.finish();
            let after = self.peek();
            if after.kind == RBrace {
                break;
            }
            if after.kind == Comma || after.kind == Semicolon {
                self.bump();
            } else if !after.after_newline {
                return self.fail(
                    after.range,
                    "expected `,`, `;`, newline, or `}` after restart arm",
                );
            }
        }
        self.expect(RBrace)?;
        self.finish();
        Ok(())
    }

    fn parse_object(&mut self) -> Result<NodeId, ()> {
        self.start(Object);
        self.parse_object_contents(false)?;
        Ok(self.finish())
    }

    /// A control body; a leading `|...|` starts a closure expression.
    fn parse_control_body(&mut self) -> Result<NodeId, ()> {
        self.start(Object);
        self.parse_object_contents(true)?;
        Ok(self.finish())
    }

    fn parse_prefixed_function(&mut self) -> Result<NodeId, ()> {
        self.start(Object);
        self.parse_params()?;
        self.parse_object_contents(true)?;
        Ok(self.finish())
    }

    fn parse_object_contents(&mut self, mut has_params: bool) -> Result<(), ()> {
        self.expect(LBrace)?;
        let mut saw_body = false;
        let mut saw_shorthand = false;
        loop {
            let token = self.peek();
            if token.kind == RBrace || token.kind == SyntaxKind::Eof {
                break;
            }
            if token.kind == Semicolon || token.kind == Comma {
                self.bump();
                continue;
            }
            if token.kind == Pipe && !has_params && !saw_body {
                let depth = self.builder.depth();
                if self.parse_params().is_err() {
                    self.builder.close_to(depth);
                    self.recover_entry();
                }
                has_params = true;
                continue;
            }
            let depth = self.builder.depth();
            match self.parse_object_entry(saw_shorthand) {
                Err(()) => {
                    self.builder.close_to(depth);
                    self.recover_entry();
                    continue;
                }
                Ok((is_slot, is_shorthand)) => {
                    if is_shorthand {
                        saw_shorthand = true;
                    }
                    if !is_slot {
                        saw_body = true;
                    }
                }
            }
            let next = self.peek();
            if next.kind == RBrace {
                break;
            }
            if next.kind == Pipe {
                continue;
            }
            if next.kind == Semicolon || next.kind == Comma {
                self.bump();
            } else if !next.after_newline {
                self.record_error(next.range, "expected a separator or `}`");
                self.recover_entry();
            }
        }
        self.expect(RBrace)?;
        Ok(())
    }

    fn parse_object_entry(&mut self, saw_shorthand: bool) -> Result<(bool, bool), ()> {
        let token = self.peek();
        if token.kind == Let || token.kind == LetStar {
            self.parse_let()?;
            return Ok((false, false));
        }
        if token.kind == Use && self.peek2().0.kind != Colon {
            self.parse_use()?;
            return Ok((false, false));
        }

        if token.kind == QuotedName {
            if self.peek2().0.kind != Colon {
                return self.fail(token.range, "a quoted name must be a slot key");
            }
            self.parse_named_slot(true)?;
            return Ok((true, false));
        }

        if token.kind == Number && self.peek2().0.kind == Colon {
            self.parse_number_slot()?;
            return Ok((true, false));
        }

        if token.kind.is_name() {
            let (next, after_next) = self.peek2();
            match next.kind {
                Colon
                    if !(self.is_contextual(token, "signal")
                        && token.range.end < next.range.start
                        && (after_next.kind.is_name() || after_next.kind == String)
                        && next.range.end == after_next.range.start) =>
                {
                    self.parse_named_slot(false)?;
                    return Ok((true, false));
                }
                GtGt | LtLt if after_next.kind == Colon => {
                    self.parse_accessor_slot()?;
                    return Ok((true, false));
                }
                Star if after_next.kind == Colon => {
                    self.parse_parent_slot()?;
                    return Ok((true, false));
                }
                Comma => {
                    self.parse_shorthand_slot()?;
                    return Ok((true, true));
                }
                _ if saw_shorthand => {
                    self.parse_shorthand_slot()?;
                    return Ok((true, true));
                }
                _ => {}
            }
        }

        self.parse_expr_stmt()?;
        Ok((false, false))
    }

    fn parse_shorthand_slot(&mut self) -> Result<NodeId, ()> {
        self.start(Slot);
        self.expect_name()?;
        Ok(self.finish())
    }

    fn parse_named_slot(&mut self, quoted: bool) -> Result<NodeId, ()> {
        self.start(Slot);
        if quoted {
            self.expect(QuotedName)?;
        } else {
            self.expect_name()?;
        }
        self.expect(Colon)?;
        self.parse_expression()?;
        Ok(self.finish())
    }

    fn parse_number_slot(&mut self) -> Result<NodeId, ()> {
        self.start(Slot);
        self.bump();
        self.expect(Colon)?;
        self.parse_expression()?;
        Ok(self.finish())
    }

    fn parse_parent_slot(&mut self) -> Result<NodeId, ()> {
        self.start(Slot);
        self.expect_name()?;
        self.expect(Star)?;
        self.expect(Colon)?;
        self.parse_expression()?;
        Ok(self.finish())
    }

    fn parse_accessor_slot(&mut self) -> Result<NodeId, ()> {
        self.start(Slot);
        self.expect_name()?;
        self.bump();
        self.expect(Colon)?;
        self.parse_expression()?;
        Ok(self.finish())
    }

    fn parse_params(&mut self) -> Result<NodeId, ()> {
        self.start(ParamList);
        self.expect(Pipe)?;
        if self.peek().kind != Pipe {
            loop {
                if self.peek().kind == Ellipsis {
                    self.bump();
                    self.expect_name()?;
                    break;
                }
                self.expect_name()?;
                if self.peek().kind != Comma {
                    break;
                }
                self.bump();
            }
        }
        self.expect(Pipe)?;
        Ok(self.finish())
    }

    fn parse_args(&mut self) -> Result<NodeId, ()> {
        self.start(ArgList);
        self.expect(LParen)?;
        loop {
            if self.peek().kind == RParen {
                break;
            }
            if self.peek().kind == Ellipsis {
                self.bump();
            }
            self.parse_expression()?;
            if self.peek().kind != Comma {
                break;
            }
            self.bump();
        }
        self.expect(RParen)?;
        Ok(self.finish())
    }

    fn parse_array(&mut self) -> Result<NodeId, ()> {
        self.start(Array);
        self.expect(LBracket)?;
        loop {
            if self.peek().kind == RBracket {
                break;
            }
            self.parse_expression()?;
            if self.peek().kind != Comma {
                break;
            }
            self.bump();
        }
        self.expect(RBracket)?;
        Ok(self.finish())
    }
}

fn expression_can_start(token: Sig, allow_newline: bool) -> bool {
    if token.after_newline && !allow_newline {
        return false;
    }
    !matches!(
        token.kind,
        SyntaxKind::Eof | RBrace | RParen | RBracket | Semicolon | Comma | Else | Catch
    )
}
