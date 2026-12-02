use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ResearchField {
    General,
    Mathematics,
    Physics,
    Chemistry,
    Biology,
    Medicine,
}

impl ResearchField {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::General => "general science",
            Self::Mathematics => "mathematics",
            Self::Physics => "physics",
            Self::Chemistry => "chemistry",
            Self::Biology => "biology",
            Self::Medicine => "medicine",
        }
    }
}

pub(crate) fn build_research_prompt(
    field: ResearchField,
    question: &str,
) -> Result<String, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("scientific question must not be empty".to_string());
    }
    if question.chars().count() > 4000 {
        return Err("scientific question must be at most 4000 characters".to_string());
    }

    let medical_note = if field == ResearchField::Medicine {
        "\nFor medical topics, provide general educational information only. Do not diagnose an individual or prescribe treatment; distinguish clinical evidence from preliminary findings and advise consulting a qualified clinician for personal decisions."
    } else {
        ""
    };

    Ok(format!(
        "Run a read-only scientific research task. Do not modify files or execute workspace-changing commands.\n\
         Field: {field}\n\
         Research question: {question}\n\n\
         Research method:\n\
         1. Restate the question precisely and identify definitions, assumptions, and the kind of claim being evaluated.\n\
         2. Use reliable, relevant sources when available. Prefer primary literature, established textbooks, official datasets, and authoritative institutions; cite titles, authors or organizations, dates, and working URLs.\n\
         3. Separate established results, evidence, hypotheses, and your own inference. Do not present correlation as causation.\n\
         4. Show the key reasoning, equations, units, and assumptions needed to check the conclusion. For mathematics, distinguish a conjecture from a proof and report formal verification only if it was actually run.\n\
         5. State uncertainty, limitations, plausible alternative explanations, and what evidence would change the conclusion.\n\
         6. Never invent sources, quotations, data, calculations, experiments, or tool results. If a source cannot be verified or browsing is unavailable, say so explicitly.\n\n\
         Response sections: Question and assumptions; Findings; Reasoning; Evidence and sources; Limitations; Conclusion and confidence.{medical_note}",
        field = field.as_str(),
        question = question,
        medical_note = medical_note,
    ))
}

#[cfg(test)]
mod tests {
    use super::{build_research_prompt, ResearchField};

    #[test]
    fn scientific_prompt_sets_evidence_and_proof_boundaries() {
        let prompt = build_research_prompt(
            ResearchField::Mathematics,
            "What is known about the Riemann hypothesis?",
        )
        .unwrap();

        assert!(prompt.contains("Field: mathematics"));
        assert!(prompt.contains("distinguish a conjecture from a proof"));
        assert!(prompt.contains("Never invent sources"));
        assert!(prompt.contains("Do not modify files"));
    }

    #[test]
    fn scientific_prompt_rejects_empty_and_overlong_questions() {
        assert!(build_research_prompt(ResearchField::Physics, "  ").is_err());
        assert!(build_research_prompt(ResearchField::Physics, &"x".repeat(4001)).is_err());
    }

    #[test]
    fn medical_prompt_includes_its_scope_limit() {
        let prompt =
            build_research_prompt(ResearchField::Medicine, "Summarize current evidence").unwrap();

        assert!(prompt.contains("Do not diagnose an individual"));
    }
}
