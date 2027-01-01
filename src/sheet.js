// Report problems in the label without changing the card layout.
async function inspectCard(frame) {
    const doc = frame.contentDocument;
    const label = frame.parentElement.querySelector("strong");
    if (!doc) {
        label.textContent = "Page unavailable";
        return;
    }
    const warnings = [];
    if (doc.querySelector('script[src$="tex-chtml-full.js"]')) {
        label.textContent = "Math pending";
        try {
            await frame.contentWindow.MathJax.startup.promise;
            if (!doc.querySelector("mjx-container") ||
                doc.querySelector("mjx-merror, [data-mjx-error]")) {
                warnings.push("Check math");
            }
        } catch {
            warnings.push("Math failed");
        }
    }
    await doc.fonts.ready;
    if (Array.from(doc.images).some(image => !image.naturalWidth)) {
        warnings.push("Missing image");
    }
    const page = doc.documentElement;
    if (page.scrollWidth > page.clientWidth) warnings.push("Too wide");
    if (page.scrollHeight > page.clientHeight) warnings.push("Too tall");
    label.textContent = warnings.join(" / ");
}
