use crate::scientific::{build_research_prompt as build_scientific_prompt, ResearchField};

pub(crate) fn build_research_prompt(question: &str) -> Result<String, String> {
    let base = build_scientific_prompt(ResearchField::Physics, question)?;
    Ok(format!(
        "{base}\n\n\
         Wormhole-specific analysis:\n\
         - State the spacetime metric, signature, coordinate ranges, units, matter model, and assumptions (for example staticity, symmetry, and asymptotic behavior). Do not silently assume an idealized metric describes a real object.\n\
         - For a Morris-Thorne traversable-wormhole metric, define the redshift function Phi(r) and shape function b(r), and check the throat conditions b(r0)=r0, b'(r0)<1, 1-b(r)/r>0 away from the throat, and finite Phi(r) to exclude horizons. Explain when these conditions do not apply to the chosen geometry.\n\
         - Derive or cite the relevant Einstein equations and stress-energy components, then check the energy conditions with sign conventions stated. Qualify any claim about exotic matter by its assumptions.\n\
         - Separate mathematical solutions of the field equations from traversability, stability, formation, observational evidence, and physical feasibility. Do not imply that a wormhole has been observed or can be engineered.\n\
         - Show enough intermediate reasoning for an expert to audit the result, and cite verifiable primary or authoritative sources. If a calculation is not actually performed, label it as a proposed calculation rather than a result."
    ))
}

#[cfg(test)]
mod tests {
    use super::build_research_prompt;

    #[test]
    fn wormhole_prompt_requires_geometry_and_physical_checks() {
        let prompt =
            build_research_prompt("What conditions allow a traversable wormhole?").unwrap();

        assert!(prompt.contains("b'(r0)<1"));
        assert!(prompt.contains("energy conditions"));
        assert!(prompt.contains("Do not imply that a wormhole has been observed"));
    }

    #[test]
    fn wormhole_prompt_rejects_empty_questions() {
        assert!(build_research_prompt(" ").is_err());
    }
}
