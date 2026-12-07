const status = document.querySelector('#copy-status');

for (const button of document.querySelectorAll('[data-copy]')) {
    if (!navigator.clipboard?.writeText) continue;
    button.hidden = false;
    let reset;
    button.addEventListener('click', async () => {
        const code = button.parentElement.nextElementSibling.querySelector('[data-snippet]');
        clearTimeout(reset);
        try {
            await navigator.clipboard.writeText(code.textContent);
            button.textContent = 'Copied';
            status.textContent = 'Code copied.';
        } catch {
            const selection = window.getSelection();
            const range = document.createRange();
            range.selectNodeContents(code);
            selection.removeAllRanges();
            selection.addRange(range);
            button.textContent = 'Selected';
            status.textContent = 'Code selected. Use your copy shortcut.';
        }
        reset = setTimeout(() => { button.textContent = 'Copy'; }, 2500);
    });
}
