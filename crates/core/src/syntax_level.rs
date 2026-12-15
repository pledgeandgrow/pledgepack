//! Which JavaScript syntax a piece of output uses that a set of target
//! engines lacks (ROADMAP-2 goals 120 and 128).
//!
//! Lowering is done by the oxc transformer; this module is the independent
//! check that it happened. It parses emitted code and reports each syntax
//! feature whose support the targets lack, using oxc's own compatibility
//! table so "lacks" means the same thing here as in the transformer.
//! Runtime APIs (`Array.prototype.at`, `Promise.allSettled`) are not
//! syntax and are not checked: they need polyfills, not lowering.

use std::collections::{BTreeSet, HashSet};

use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::ast_visit::{Visit, walk};
use oxc::parser::Parser;
use oxc::semantic::ScopeFlags;
use oxc::span::SourceType;
use oxc::transformer::{ESFeature, EngineTargets};

/// Parse a target the way `build.target` is parsed: an esbuild-style
/// target (`es2015`, `chrome61`, `node18`) or a browserslist query.
pub fn parse_targets(target: &str) -> Result<EngineTargets, String> {
    EngineTargets::from_target(target).or_else(|_| EngineTargets::try_from_query(target))
}

/// The syntax features `code` (a classic script) uses that `targets` lack,
/// by name (`ES2020NullishCoalescingOperator`). `Err` when the code does
/// not parse at all.
pub fn unsupported_syntax(code: &str, targets: &EngineTargets) -> Result<BTreeSet<String>, String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::cjs()).parse();
    if parsed.panicked || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(|e| e.to_string())
            .unwrap_or_default();
        return Err(format!("output does not parse: {first}"));
    }
    let mut v = Features::default();
    v.visit_program(&parsed.program);
    Ok(v.used
        .into_iter()
        .filter(|f| targets.has_feature(*f))
        .map(|f| format!("{f:?}"))
        .collect())
}

#[derive(Default)]
struct Features {
    used: HashSet<ESFeature>,
}

impl Features {
    fn add(&mut self, f: ESFeature) {
        self.used.insert(f);
    }
}

impl<'a> Visit<'a> for Features {
    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.add(ESFeature::ES2015ArrowFunctions);
        if it.r#async {
            self.add(ESFeature::ES2017AsyncToGenerator);
        }
        walk::walk_arrow_function_expression(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        match (it.r#async, it.generator) {
            (true, true) => self.add(ESFeature::ES2018AsyncGeneratorFunctions),
            (true, false) => self.add(ESFeature::ES2017AsyncToGenerator),
            (false, true) => self.add(ESFeature::ES2015Regenerator),
            _ => {}
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        self.add(ESFeature::ES2015Classes);
        walk::walk_class(self, it);
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        self.add(ESFeature::ES2022ClassProperties);
        walk::walk_property_definition(self, it);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if matches!(it.key, PropertyKey::PrivateIdentifier(_)) {
            self.add(ESFeature::ES2022PrivateMethods);
        }
        walk::walk_method_definition(self, it);
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        self.add(ESFeature::ES2022ClassStaticBlock);
        walk::walk_static_block(self, it);
    }

    fn visit_private_in_expression(&mut self, it: &PrivateInExpression<'a>) {
        self.add(ESFeature::ES2022PrivatePropertyInObject);
        walk::walk_private_in_expression(self, it);
    }

    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        self.add(ESFeature::ES2015TemplateLiterals);
        walk::walk_template_literal(self, it);
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        if it.operator == BinaryOperator::Exponential {
            self.add(ESFeature::ES2016ExponentiationOperator);
        }
        walk::walk_binary_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        match it.operator {
            AssignmentOperator::Exponential => self.add(ESFeature::ES2016ExponentiationOperator),
            AssignmentOperator::LogicalAnd
            | AssignmentOperator::LogicalOr
            | AssignmentOperator::LogicalNullish => {
                self.add(ESFeature::ES2021LogicalAssignmentOperators)
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        if it.operator == LogicalOperator::Coalesce {
            self.add(ESFeature::ES2020NullishCoalescingOperator);
        }
        walk::walk_logical_expression(self, it);
    }

    fn visit_chain_expression(&mut self, it: &ChainExpression<'a>) {
        self.add(ESFeature::ES2020OptionalChaining);
        walk::walk_chain_expression(self, it);
    }

    fn visit_object_expression(&mut self, it: &ObjectExpression<'a>) {
        if it
            .properties
            .iter()
            .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)))
        {
            self.add(ESFeature::ES2018ObjectRestSpread);
        }
        walk::walk_object_expression(self, it);
    }

    fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
        self.add(ESFeature::ES2015Destructuring);
        if it.rest.is_some() {
            self.add(ESFeature::ES2018ObjectRestSpread);
        }
        walk::walk_object_pattern(self, it);
    }

    fn visit_object_assignment_target(&mut self, it: &ObjectAssignmentTarget<'a>) {
        self.add(ESFeature::ES2015Destructuring);
        if it.rest.is_some() {
            self.add(ESFeature::ES2018ObjectRestSpread);
        }
        walk::walk_object_assignment_target(self, it);
    }

    fn visit_array_pattern(&mut self, it: &ArrayPattern<'a>) {
        self.add(ESFeature::ES2015Destructuring);
        walk::walk_array_pattern(self, it);
    }

    fn visit_spread_element(&mut self, it: &SpreadElement<'a>) {
        self.add(ESFeature::ES2015Spread);
        walk::walk_spread_element(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.add(if it.r#await {
            ESFeature::ES2018AsyncGeneratorFunctions
        } else {
            ESFeature::ES2015ForOf
        });
        walk::walk_for_of_statement(self, it);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if it.param.is_none() {
            self.add(ESFeature::ES2019OptionalCatchBinding);
        }
        walk::walk_catch_clause(self, it);
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        match it.kind {
            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                self.add(ESFeature::ES2015BlockScoping)
            }
            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing => {
                self.add(ESFeature::ES2026ExplicitResourceManagement)
            }
            VariableDeclarationKind::Var => {}
        }
        walk::walk_variable_declaration(self, it);
    }

    fn visit_big_int_literal(&mut self, it: &BigIntLiteral<'a>) {
        self.add(ESFeature::ES2020BigInt);
        walk::walk_big_int_literal(self, it);
    }

    fn visit_numeric_literal(&mut self, it: &NumericLiteral<'a>) {
        if it.raw.is_some_and(|r| r.contains('_')) {
            self.add(ESFeature::ES2021NumericSeparator);
        }
        walk::walk_numeric_literal(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lacks(code: &str, target: &str) -> BTreeSet<String> {
        unsupported_syntax(code, &parse_targets(target).unwrap()).unwrap()
    }

    #[test]
    fn reports_only_what_the_target_lacks() {
        let code = "var a = o?.b ?? 1; x ??= 2; var y = 2 ** 3; class C { f = 1; static {} }";
        let es2015 = lacks(code, "es2015");
        for f in [
            "ES2020OptionalChaining",
            "ES2020NullishCoalescingOperator",
            "ES2021LogicalAssignmentOperators",
            "ES2016ExponentiationOperator",
            "ES2022ClassProperties",
            "ES2022ClassStaticBlock",
        ] {
            assert!(es2015.contains(f), "{f} missing from {es2015:?}");
        }
        assert!(
            !es2015.contains("ES2015Classes"),
            "es2015 has classes: {es2015:?}"
        );
        assert!(lacks(code, "es2022").is_empty());
        assert!(lacks(code, "esnext").is_empty());
    }

    #[test]
    fn pre_es2015_engine_flags_es2015_syntax_and_unparsable_code_is_an_error() {
        let es5 = lacks("const f = () => `t`; for (const x of []) {}", "chrome40");
        assert!(es5.contains("ES2015ArrowFunctions") && es5.contains("ES2015TemplateLiterals"));
        assert!(es5.contains("ES2015BlockScoping") && es5.contains("ES2015ForOf"));
        assert!(unsupported_syntax("var = ;", &parse_targets("chrome40").unwrap()).is_err());
    }
}
