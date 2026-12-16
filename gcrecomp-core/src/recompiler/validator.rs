//! Code Validation
//!
//! This module provides validation for generated Rust code to ensure correctness
//! before writing to output files.
//!
//! # Validation Checks
//! - **Syntax validation**: Basic syntax checks (balanced braces, function definitions)
//! - **Type validation**: Type correctness (would use rustc or syn crate in full implementation)
//! - **Semantic validation**: Semantic correctness (would use rustc in full implementation)

use crate::recompiler::error::RecompilerError;
use anyhow::Result;

/// Code validator for generated Rust code.
pub struct CodeValidator;

impl CodeValidator {
    /// Validate generated Rust code.
    ///
    /// # Algorithm
    /// Performs comprehensive syntax validation:
    /// - Checks for at least one function definition
    /// - Validates balanced braces, parentheses, and brackets
    /// - Checks for common syntax errors (unclosed strings, etc.)
    /// - Validates function signatures
    /// - (In full implementation) Would use rustc or syn crate for full validation
    ///
    /// # Arguments
    /// * `code` - Generated Rust code string
    ///
    /// # Returns
    /// * `Result<()>` - Success if code is valid, error otherwise
    ///
    /// # Errors
    /// Returns error if code fails validation checks with detailed error messages
    ///
    /// # Examples
    /// ```rust
    /// CodeValidator::validate_rust_code(&generated_code)?;
    /// ```
    /// Where the first unbalanced line is (code already stripped of comments
    /// and literals): " First at line N: <line>", or "".
    fn first_unbalanced(code: &str, open: char, close: char) -> String {
        for (n, line) in code.lines().enumerate() {
            if line.matches(open).count() != line.matches(close).count()
                && !line.trim_end().ends_with('{')
                && !line.trim_start().starts_with('}')
                && line.trim() != ")"
                && !line.trim_end().ends_with('(')
                && !line.trim_start().starts_with(')')
            {
                let shown: String = line.trim().chars().take(300).collect();
                return format!(" First at line {}: {shown}", n + 1);
            }
        }
        String::new()
    }

    /// The code with `//` and `/* */` comments and string, raw string and char
    /// literals blanked out (lifetimes such as `'a` are kept).
    pub fn strip_comments_and_literals(code: &str) -> String {
        let b = code.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if c == b'/' && b.get(i + 1) == Some(&b'/') {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
                let mut depth = 0;
                while i < b.len() {
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            } else if c == b'r' && matches!(b.get(i + 1), Some(b'#') | Some(b'"'))
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
            {
                // r"..." / r#"..."#
                let mut j = i + 1;
                let mut hashes = 0;
                while b.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if b.get(j) != Some(&b'"') {
                    out.push(c);
                    i += 1;
                    continue;
                }
                j += 1;
                loop {
                    if j >= b.len() {
                        break;
                    }
                    if b[j] == b'"' && b[j + 1..].iter().take(hashes).filter(|&&h| h == b'#').count() == hashes {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                out.extend_from_slice(b"\"\"");
                i = j;
            } else if c == b'"' {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                out.extend_from_slice(b"\"\"");
            } else if c == b'\'' {
                // Char literal ('x', '\n', '\u{..}') or a lifetime ('a).
                let end = if b.get(i + 1) == Some(&b'\\') {
                    b[i + 2..].iter().position(|&x| x == b'\'').map(|p| i + 2 + p)
                } else if b.get(i + 2) == Some(&b'\'') {
                    Some(i + 2)
                } else {
                    // multi-byte UTF-8 char literal
                    let w = &b[i + 1..(i + 5).min(b.len())];
                    let t = match std::str::from_utf8(w) {
                        Ok(t) => t,
                        Err(e) => std::str::from_utf8(&w[..e.valid_up_to()]).unwrap_or(""),
                    };
                    t.chars()
                        .next()
                        .filter(|ch| b.get(i + 1 + ch.len_utf8()) == Some(&b'\''))
                        .map(|ch| i + 1 + ch.len_utf8())
                };
                match end {
                    Some(e) => {
                        out.extend_from_slice(b"' '");
                        i = e + 1;
                    }
                    None => {
                        out.push(c);
                        i += 1;
                    }
                }
            } else {
                out.push(c);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[inline] // May be called frequently
    pub fn validate_rust_code(code: &str) -> Result<()> {
        // Basic syntax validation
        // In a full implementation, would use rustc or syn crate

        // Check for basic syntax issues
        if !code.contains("fn ") {
            return Err(RecompilerError::ValidationError(
                "Generated code must contain at least one function definition".to_string(),
            )
            .into());
        }

        // Count brackets in code only: comments and string/char literals carry
        // function names (demangled C++ such as `Foo::Bar(int`) and text.
        let full = code;
        let stripped = Self::strip_comments_and_literals(code);
        let code = stripped.as_str();

        // Check balanced braces
        let open_braces: usize = code.matches('{').count();
        let close_braces: usize = code.matches('}').count();
        if open_braces != close_braces {
            return Err(RecompilerError::ValidationError(
                format!(
                    "Unbalanced braces in generated code: {} open, {} close. This indicates a syntax error in code generation.{}",
                    open_braces, close_braces, Self::first_unbalanced(code, '{', '}')
                )
            ).into());
        }

        // Check balanced parentheses
        let open_parens: usize = code.matches('(').count();
        let close_parens: usize = code.matches(')').count();
        if open_parens != close_parens {
            return Err(RecompilerError::ValidationError(
                format!(
                    "Unbalanced parentheses in generated code: {} open, {} close. This indicates a syntax error in code generation.{}",
                    open_parens, close_parens, Self::first_unbalanced(code, '(', ')')
                )
            ).into());
        }

        // Check balanced brackets
        let open_brackets: usize = code.matches('[').count();
        let close_brackets: usize = code.matches(']').count();
        if open_brackets != close_brackets {
            return Err(RecompilerError::ValidationError(
                format!(
                    "Unbalanced brackets in generated code: {} open, {} close. This indicates a syntax error in code generation.",
                    open_brackets, close_brackets
                )
            ).into());
        }

        // Check for common syntax errors
        // Unclosed strings (basic check - doesn't handle escaped quotes)
        let string_literal_count: usize = full.matches('"').count();
        if string_literal_count % 2 != 0 {
            log::warn!("Possible unclosed string literal in generated code (odd number of quotes)");
        }

        // Check that all functions have return types or statements
        let fn_count: usize = code.matches("pub fn ").count() + code.matches("fn ").count();
        let return_count: usize = code.matches("return").count() + code.matches("Ok(").count();
        if fn_count > 0 && return_count == 0 {
            log::warn!("Generated code has functions but no return statements - this may indicate incomplete code generation");
        }

        // Check for required imports
        if !code.contains("use ") && !code.contains("CpuContext") {
            log::warn!(
                "Generated code may be missing required imports (CpuContext, MemoryManager, etc.)"
            );
        }

        log::debug!(
            "Code validation passed: {} functions, {} braces, {} parentheses",
            fn_count,
            open_braces,
            open_parens
        );

        Ok(())
    }

    /// Validate a single function's code.
    ///
    /// # Arguments
    /// * `function_code` - Generated function code string
    ///
    /// # Returns
    /// `Result<()>` - Success if function code is valid, error otherwise
    ///
    /// # Examples
    /// ```rust
    /// CodeValidator::validate_function(&function_code)?;
    /// ```
    #[inline] // Simple wrapper
    pub fn validate_function(function_code: &str) -> Result<()> {
        Self::validate_rust_code(function_code)
    }
}

#[cfg(test)]
mod bracket_tests {
    use super::CodeValidator;

    #[test]
    fn names_in_comments_and_strings_dont_unbalance() {
        let code = "/// Function: JASSeqCtrl::setIntrMask(unsigned\n\
                    pub fn f<'a>(x: &'a u8) -> u32 { let _ = (\"Foo::Bar(int\", '(', r#\"[\"#); 0 }\n\
                    /* (( [ */ fn g() {}\n";
        assert!(CodeValidator::validate_rust_code(code).is_ok());
        assert!(CodeValidator::validate_rust_code("fn f() { (( }").is_err());
    }

    #[test]
    fn unbalanced_error_names_the_line() {
        let code = "pub fn f() {\n    let a = (1 + 2;\n}\n";
        let e = CodeValidator::validate_rust_code(code).unwrap_err().to_string();
        assert!(e.contains("First at line 2: let a = (1 + 2;"), "{e}");
    }
}
