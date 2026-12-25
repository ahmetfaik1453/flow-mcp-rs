use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Technique {
    pub id: &'static str,
    pub category: &'static str,
    pub name: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs: Option<&'static str>,
    pub phrase: &'static str,
}

pub const TECHNIQUES: &[Technique] = &[
    // camera
    Technique { id: "dolly-zoom", category: "camera", name: "Dolly zoom (vertigo)", needs: None, phrase: "Dolly zoom: the camera tracks backward while zooming in, the subject stays the same size in frame while the background stretches away behind them." },
    Technique { id: "snap-zoom-eyes", category: "camera", name: "Snap zoom to eyes", needs: None, phrase: "Sudden snap zoom from a medium shot straight into an extreme close-up of the eyes, ending perfectly sharp." },
    Technique { id: "crash-zoom", category: "camera", name: "Crash zoom", needs: None, phrase: "Aggressive crash zoom toward the subject that stops abruptly with a slight impact shake." },
    Technique { id: "orbit-360", category: "camera", name: "Orbit 360", needs: None, phrase: "The camera orbits a full 360 degrees around the subject at constant height while the subject stays frozen in place, bullet-time style." },
    Technique { id: "frozen-time", category: "camera", name: "Frozen time", needs: None, phrase: "Time is frozen: droplets, debris and fabric hang motionless in the air while the camera glides slowly through the scene." },
    Technique { id: "speed-ramp", category: "camera", name: "Speed ramp", needs: None, phrase: "One continuous shot with a speed ramp: slow motion, a burst of fast motion, then slow motion again, no cuts." },
    Technique { id: "fpv-flythrough", category: "camera", name: "FPV fly-through", needs: None, phrase: "FPV drone shot flying fast and low, weaving between obstacles in a single continuous take." },
    Technique { id: "pull-back-reveal", category: "camera", name: "Pull-back reveal", needs: None, phrase: "The camera pulls straight back from a close-up to a very wide shot, revealing the true scale of the surroundings." },
    Technique { id: "static", category: "camera", name: "Locked-off static", needs: None, phrase: "Locked-off static camera on a tripod, no camera movement, no cuts, a single framing for the whole shot." },
    Technique { id: "handheld", category: "camera", name: "Handheld documentary", needs: None, phrase: "Handheld documentary camera with subtle natural shake and small reframing, observational feel." },
    Technique { id: "lateral-track", category: "camera", name: "Lateral tracking", needs: None, phrase: "The camera tracks sideways parallel to the subject at a steady pace, foreground elements sliding past for parallax." },
    Technique { id: "crane-up", category: "camera", name: "Crane up", needs: None, phrase: "The camera cranes smoothly upward from eye level to a high angle, opening the scene from above." },
    Technique { id: "top-down", category: "camera", name: "Top-down", needs: None, phrase: "Strict top-down overhead shot, camera pointing straight down, perfectly perpendicular to the surface." },
    Technique { id: "zoom-out-to-space", category: "camera", name: "Zoom out to space", needs: None, phrase: "One continuous pull-back that starts on the subject and rises through the clouds until the whole Earth is visible from space." },
    // product
    Technique { id: "hero-rotation", category: "product", name: "Hero rotation", needs: Some("one product photo as reference_images"), phrase: "The exact product from the reference image rotates slowly on a dark studio pedestal, rim light tracing its edges, shape and label unchanged." },
    Technique { id: "levitation", category: "product", name: "Levitation", needs: Some("one product photo as reference_images"), phrase: "The exact product from the reference image floats in mid-air and turns slowly, soft shadow beneath it, premium studio look." },
    Technique { id: "liquid-splash", category: "product", name: "Liquid splash", needs: Some("one product photo as reference_images"), phrase: "Liquid splashes around the product in extreme slow motion, droplets catching the light, the product stays sharp and unchanged." },
    Technique { id: "macro-bokeh", category: "product", name: "Macro bokeh", needs: Some("one product photo as reference_images"), phrase: "Extreme macro close-up gliding across the product surface, shallow depth of field, golden bokeh highlights in the background." },
    Technique { id: "turntable", category: "product", name: "Turntable", needs: Some("one product photo as reference_images"), phrase: "The product sits on a slowly rotating turntable, camera completely static, clean seamless backdrop, even soft light." },
    Technique { id: "bloom", category: "product", name: "Bloom timelapse", needs: None, phrase: "Flower buds around the product open in timelapse, fresh natural light, the product stays still in the centre." },
    Technique { id: "inner-glow", category: "product", name: "Inner glow", needs: Some("one product photo as reference_images"), phrase: "The product begins to glow from within, light pulsing softly through it and spilling onto the dark surroundings." },
    Technique { id: "talking-avatar", category: "product", name: "Talking avatar", needs: Some("one portrait as first_frame, the line in quotes in the prompt"), phrase: "The person looks into the camera and speaks the quoted line with natural facial expressions and accurate lip sync, static medium close-up." },
    // transitions (first_frame + last_frame)
    Technique { id: "whip-pan", category: "transition", name: "Whip pan", needs: Some("first_frame and last_frame"), phrase: "A fast whip pan with heavy motion blur sweeps the first scene away and lands on the final frame." },
    Technique { id: "into-the-screen", category: "transition", name: "Into the screen", needs: Some("first_frame and last_frame"), phrase: "The camera pushes into a screen inside the first frame until its image fills the view and becomes the final frame." },
    Technique { id: "seamless-loop", category: "transition", name: "Seamless loop", needs: Some("the same image as first_frame and last_frame"), phrase: "The motion ends exactly where it started so the clip loops seamlessly with no visible seam." },
    Technique { id: "before-after", category: "transition", name: "Before / after", needs: Some("first_frame and last_frame"), phrase: "The first frame transforms smoothly and continuously into the final frame, camera static, a clear before-and-after change." },
    Technique { id: "match-cut", category: "transition", name: "Match cut morph", needs: Some("first_frame and last_frame"), phrase: "The main shapes of the first frame flow and morph into the matching shapes of the final frame." },
    Technique { id: "logo-resolve", category: "transition", name: "Logo resolve", needs: Some("logo image as last_frame"), phrase: "The elements of the scene break apart, swirl together and assemble into the logo shown in the final frame." },
    Technique { id: "particle-dissolve", category: "transition", name: "Particle dissolve", needs: Some("first_frame and last_frame"), phrase: "The subject disintegrates into fine particles that drift and reassemble into the subject of the final frame." },
    Technique { id: "axis-flip", category: "transition", name: "Axis flip", needs: Some("first_frame and last_frame"), phrase: "The camera rolls a full turn around its lens axis and settles on the final frame as the new scene." },
    // image commands (type: image, photo as reference_images)
    Technique { id: "img-hero-shot", category: "image", name: "Product hero shot", needs: Some("product photo as reference_images"), phrase: "Turn this product photo into a premium studio hero shot on a dark pedestal with controlled rim lighting; keep the product identical." },
    Technique { id: "img-white-bg", category: "image", name: "White background", needs: Some("product photo as reference_images"), phrase: "Place the same product on a pure white seamless background with a soft natural shadow, marketplace listing style; keep the product identical." },
    Technique { id: "img-cleanup", category: "image", name: "Remove clutter", needs: Some("photo as reference_images"), phrase: "Remove clutter and stray objects from the image; leave everything else exactly as it is." },
    Technique { id: "img-restore", category: "image", name: "Restore old photo", needs: Some("photo as reference_images"), phrase: "Restore this old photograph: remove scratches and dust, recover natural colour, keep every face exactly as it is." },
    Technique { id: "img-figurine", category: "image", name: "Collectible figurine", needs: Some("portrait as reference_images"), phrase: "Turn the person in the photo into a detailed collectible figurine on a round display stand, on a desk, realistic product photography." },
    Technique { id: "img-outfit", category: "image", name: "Change outfit", needs: Some("portrait as reference_images, describe the outfit"), phrase: "Keep the same person, face, pose and background; change only the clothing as described." },
    Technique { id: "img-flat-lay", category: "image", name: "Flat lay", needs: None, phrase: "Neat flat lay of the items shot strictly from above on a clean surface, even soft light." },
    Technique { id: "img-cinematic", category: "image", name: "Cinematic keyframe", needs: None, phrase: "Cinematic film still, 85mm lens, shallow depth of field, golden hour light, subtle film grain." },
    Technique { id: "img-insert-person", category: "image", name: "Person into scene", needs: Some("two reference_images: the person and the scene"), phrase: "Place the person from the first image into the scene from the second image with matching light and perspective; keep the face unchanged." },
];

pub fn technique_by_id(id: &str) -> Option<&'static Technique> {
    TECHNIQUES.iter().find(|t| t.id == id)
}

pub fn techniques_by_category(category: Option<&str>) -> Vec<&'static Technique> {
    TECHNIQUES
        .iter()
        .filter(|t| match category {
            Some(c) => t.category == c,
            None => true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_techniques_lookup() {
        assert_eq!(TECHNIQUES.len(), 39);
        assert!(technique_by_id("orbit-360").is_some());
        assert!(technique_by_id("nonexistent").is_none());
        assert_eq!(techniques_by_category(Some("camera")).len(), 14);
        assert_eq!(techniques_by_category(Some("product")).len(), 8);
        assert_eq!(techniques_by_category(Some("transition")).len(), 8);
        assert_eq!(techniques_by_category(Some("image")).len(), 9);
    }
}
