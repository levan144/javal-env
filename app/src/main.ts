import { mount } from "svelte";
import App from "./App.svelte";
import "./app.css";
import { savedTheme, setTheme } from "./lib/theme";

setTheme(savedTheme());

const target = document.getElementById("app");
if (!target) throw new Error("missing #app");
export default mount(App, { target });
