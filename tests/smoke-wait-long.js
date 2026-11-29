// Keeps a --smoke-js session open for long CDP-driven exploration (1 h).
await new Promise(r => setTimeout(r, 3600000));
return "done";
