// The link's token is in the address bar and in history; the form carries it now. Cosmetic: the
// page works without this, and it runs only on the pages a mail links to.
history.replaceState(null, "", location.pathname);
