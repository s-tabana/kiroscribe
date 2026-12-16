import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { CompanionWindow } from "./components/CompanionWindow";
import { MeetingPopup } from "./components/MeetingPopup";
import { BackendContext, createDefaultBackend } from "./lib/backend";
import { installDebugLogging } from "./lib/debugLog";
import "./styles.css";

const backend = createDefaultBackend();
// 会議検出のポップアップは「#/popup」、相棒専用のウィンドウは「#/companion」で同じ画面のコードを開く
const isPopup = window.location.hash.startsWith("#/popup");
const isCompanion = window.location.hash.startsWith("#/companion");
if (isPopup) document.documentElement.classList.add("is-popup");
if (isCompanion) document.documentElement.classList.add("is-companion");
installDebugLogging(backend, window, isPopup ? "popup" : isCompanion ? "companion" : "main");

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <BackendContext.Provider value={backend}>
      {isPopup ? <MeetingPopup /> : isCompanion ? <CompanionWindow /> : <App />}
    </BackendContext.Provider>
  </StrictMode>,
);
