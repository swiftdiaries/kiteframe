use super::super::Span;
use super::super::ast::{DurationAst, FieldAst, GoalConditionAst, PersistentAgentAst};
use super::super::lexer::TokenKind;
use super::{Parser, valid_goal_criterion_id};

const OLD_FORM_DECLARATIONS: &[&str] = &["entry", "task", "events", "context", "wait"];
const BODY_KEYWORDS: &[&str] = &[
    "goal", "wake", "limits", "run", "may", "when", "entry", "task", "events", "context", "wait",
    "agent",
];
const OLD_FORM_LIMITS: &[&str] = &[
    "steps",
    "model_turns_per_task",
    "tool_calls_per_response",
    "parallel_branches",
    "response_item_bytes",
    "active_execution_seconds",
    "elapsed_seconds",
];

/// Declarations a later step adds, with the message that names that step.
fn later_declaration(keyword: &str) -> Option<&'static str> {
    match keyword {
        "run" => Some("`run` is not yet supported; step 2 (Repair) adds it"),
        "may" => Some("`may` is not yet supported; step 2 (Repair) adds it"),
        "when" => Some("`when met` is not yet supported; step 4 (Follow) adds it"),
        _ => None,
    }
}

fn later_limit(key: &str) -> Option<&'static str> {
    match key {
        "runs" => Some("limit `runs` is not yet supported; step 2 (Repair) adds it"),
        "spend" => Some("limit `spend` is not yet supported; step 2 (Repair) adds it"),
        "chain" => Some("limit `chain` is not yet supported; step 4 (Follow) adds it"),
        _ => None,
    }
}

impl Parser {
    /// Parses the body of an agent declared without `->`. The name and inputs are already read.
    pub(super) fn persistent_agent(
        &mut self,
        start: usize,
        name: String,
        inputs: Vec<FieldAst>,
    ) -> Option<PersistentAgentAst> {
        self.expect_lbrace();
        let mut goal = None;
        let mut wake_every = None;
        let mut wake_count = 0usize;
        let mut elapsed = None;
        let mut elapsed_count = 0usize;
        let mut saw_limits = false;
        while !self.at_rbrace() && !self.at_eof() {
            let span = self.current_span();
            if self.keyword("goal") {
                let conditions = self.goal_conditions()?;
                if goal.replace(conditions).is_some() {
                    self.error(
                        "duplicate_goal",
                        "agent has duplicate goal declaration",
                        span,
                    );
                }
            } else if self.keyword("wake") {
                if self.keyword("every") {
                    wake_count += 1;
                    if wake_count > 1 {
                        self.error(
                            "duplicate_wake",
                            "agent has more than one `wake every` declaration",
                            span,
                        );
                    }
                    if let Some(duration) = self.duration() {
                        wake_every.get_or_insert(duration);
                    }
                } else if self.keyword("on") {
                    self.error(
                        "not_yet_supported",
                        "`wake on` is not yet supported; no step adds it yet",
                        span,
                    );
                    self.skip_to_next_declaration();
                } else {
                    self.error(
                        "invalid_wake",
                        "wake must be followed by `every <duration>`",
                        self.current_span(),
                    );
                    self.skip_to_next_declaration();
                }
            } else if self.keyword("limits") {
                if saw_limits {
                    self.error(
                        "duplicate_agent_limits",
                        "agent has duplicate limits declaration",
                        span,
                    );
                }
                saw_limits = true;
                self.persistent_limits(&mut elapsed, &mut elapsed_count)?;
            } else if let Some(message) = self.current_identifier().and_then(later_declaration) {
                self.advance();
                self.error("not_yet_supported", message, span);
                self.skip_to_next_declaration();
            } else if self
                .current_identifier()
                .is_some_and(|keyword| OLD_FORM_DECLARATIONS.contains(&keyword))
            {
                self.advance();
                self.error(
                    "old_form_declaration",
                    "an agent without `->` declares goal, wake and limits, not entry, task, events, context or wait",
                    span,
                );
                self.skip_to_next_declaration();
            } else if self.keyword("agent") {
                self.error(
                    "nested_agent_not_allowed",
                    "agent definitions cannot be nested",
                    span,
                );
                self.skip_declaration_body();
            } else {
                self.error(
                    "invalid_agent_body",
                    "agent body accepts only goal, wake and limits declarations",
                    span,
                );
                self.advance();
            }
        }
        self.expect_rbrace();
        let span = Span {
            start,
            end: self.previous_span().end,
        };
        if goal.is_none() {
            self.error("missing_goal", "agent requires a goal declaration", span);
        }
        if wake_count == 0 {
            self.error(
                "missing_wake",
                "agent requires one `wake every <duration>` declaration",
                span,
            );
        }
        if elapsed_count == 0 {
            self.error(
                "missing_elapsed_limit",
                "agent requires `limits { elapsed: <duration> }`",
                span,
            );
        }
        Some(PersistentAgentAst {
            name,
            inputs,
            goal: goal?,
            wake_every: wake_every?,
            elapsed: elapsed?,
            span,
        })
    }

    fn goal_conditions(&mut self) -> Option<Vec<GoalConditionAst>> {
        self.expect_lbrace();
        let mut conditions: Vec<GoalConditionAst> = Vec::new();
        while !self.at_rbrace() && !self.at_eof() {
            let name_span = self.current_span();
            let name = self.identifier()?;
            if !valid_goal_criterion_id(&name) {
                self.error(
                    "invalid_goal_condition",
                    "goal condition name must be lowercase letters, digits and underscores, starting with a letter, at most 64 bytes",
                    name_span,
                );
            }
            if conditions.iter().any(|condition| condition.name == name) {
                self.error(
                    "duplicate_goal_condition",
                    "goal condition is duplicated",
                    name_span,
                );
            }
            self.expect_colon();
            let type_span = self.current_span();
            let evidence_type = self.string()?;
            if !crate::ingress::valid_semantic_name(&evidence_type)
                || !crate::goal::evidence_type(&evidence_type)
            {
                self.error(
                    "invalid_evidence_type",
                    "goal condition type must be dotted parts of lowercase letters, digits and underscores, each starting with a letter, ending in .v<positive integer>, at most 128 bytes",
                    type_span,
                );
            }
            if self.current_identifier() == Some("for") {
                self.error(
                    "not_yet_supported",
                    "`for <duration>` is not yet supported; step 4 (Follow) adds it",
                    self.current_span(),
                );
                self.advance();
                self.skip_hold();
            }
            conditions.push(GoalConditionAst {
                name,
                evidence_type,
                span: Span {
                    start: name_span.start,
                    end: self.previous_span().end,
                },
            });
            self.optional_comma();
        }
        self.expect_rbrace();
        Some(conditions)
    }

    fn persistent_limits(
        &mut self,
        elapsed: &mut Option<DurationAst>,
        elapsed_count: &mut usize,
    ) -> Option<()> {
        self.expect_lbrace();
        while !self.at_rbrace() && !self.at_eof() {
            let key_span = self.current_span();
            let key = self.identifier()?;
            self.expect_colon();
            if key == "elapsed" {
                *elapsed_count += 1;
                if *elapsed_count > 1 {
                    self.error(
                        "duplicate_agent_limit",
                        "agent limit is duplicated",
                        key_span,
                    );
                }
                if let Some(duration) = self.duration() {
                    elapsed.get_or_insert(duration);
                }
            } else {
                if let Some(message) = later_limit(&key) {
                    self.error("not_yet_supported", message, key_span);
                } else if OLD_FORM_LIMITS.contains(&key.as_str()) {
                    self.error(
                        "old_form_declaration",
                        "an agent without `->` accepts only the `elapsed` limit",
                        key_span,
                    );
                } else {
                    self.error(
                        "unsupported_agent_limit",
                        "unsupported agent limit",
                        key_span,
                    );
                }
                self.skip_quantity();
            }
            self.optional_comma();
        }
        self.expect_rbrace();
        Some(())
    }

    /// Reads `<whole number><unit>` with no space between them. Units are s, m, h and d.
    fn duration(&mut self) -> Option<DurationAst> {
        let number = self.current().clone();
        let TokenKind::Number(digits) = &number.kind else {
            self.error(
                "invalid_duration",
                "expected a duration such as 15m",
                number.span,
            );
            return None;
        };
        self.advance();
        let unit = match &self.current().kind {
            TokenKind::Identifier(unit) if self.current_span().start == number.span.end => {
                unit.clone()
            }
            _ => {
                self.error(
                    "invalid_duration",
                    "a duration needs a unit (s, m, h or d) directly after the number",
                    number.span,
                );
                return None;
            }
        };
        let span = Span {
            start: number.span.start,
            end: self.current_span().end,
        };
        self.advance();
        let unit_seconds: u64 = match unit.as_str() {
            "s" => 1,
            "m" => 60,
            "h" => 3_600,
            "d" => 86_400,
            _ => {
                self.error(
                    "invalid_duration",
                    "duration unit must be s, m, h or d",
                    span,
                );
                return None;
            }
        };
        let Some(seconds) = digits
            .parse::<u64>()
            .ok()
            .and_then(|count| count.checked_mul(unit_seconds))
        else {
            self.error(
                "invalid_duration",
                "duration must be a whole number of units that fits in 64-bit seconds",
                span,
            );
            return None;
        };
        if seconds == 0 {
            self.error("invalid_duration", "duration must be positive", span);
            return None;
        }
        Some(DurationAst { seconds, span })
    }

    /// Skips the operand of an unsupported `for`, such as `48h` or `200 traces`.
    fn skip_hold(&mut self) {
        if !matches!(self.current().kind, TokenKind::Number(_)) {
            return;
        }
        self.advance();
        let followed_by_colon = matches!(
            self.tokens.get(self.position + 1).map(|token| &token.kind),
            Some(TokenKind::Colon)
        );
        if self.current_identifier().is_some() && !followed_by_colon {
            self.advance();
        }
    }

    /// Skips a limit value such as `40` or `20usd`.
    fn skip_quantity(&mut self) {
        let TokenKind::Number(_) = self.current().kind else {
            self.error(
                "expected_positive_integer",
                "expected a limit value",
                self.current_span(),
            );
            return;
        };
        let number_end = self.current_span().end;
        self.advance();
        if self.current_identifier().is_some() && self.current_span().start == number_end {
            self.advance();
        }
    }

    /// Error recovery: skips to the next body keyword or the agent's closing brace.
    fn skip_to_next_declaration(&mut self) {
        let mut depth = 0usize;
        while !self.at_eof() {
            match &self.current().kind {
                TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                TokenKind::Identifier(word)
                    if depth == 0 && BODY_KEYWORDS.contains(&word.as_str()) =>
                {
                    return;
                }
                _ => {}
            }
            self.advance();
        }
    }

    fn current_identifier(&self) -> Option<&str> {
        match &self.current().kind {
            TokenKind::Identifier(value) => Some(value),
            _ => None,
        }
    }
}
