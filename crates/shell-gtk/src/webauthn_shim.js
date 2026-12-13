(() => {
  "use strict";

  const MARKER = Symbol.for("cavatina.webauthn.installed");
  if (window[MARKER]) {
    return;
  }

  const defineProp = Object.defineProperty;
  const defineProps = Object.defineProperties;
  const objKeys = Object.keys;
  const objCreate = Object.create;
  const jsonStringify = JSON.stringify;
  const jsonParse = JSON.parse;
  const btoaFn = btoa;
  const atobFn = atob;
  const DomExceptionCtor = DOMException;
  const TypeErrorCtor = TypeError;
  const Uint8ArrayCtor = Uint8Array;
  const ArrayBufferCtor = ArrayBuffer;
  const isView = ArrayBuffer.isView;
  const isArray = Array.isArray;
  const PromiseCtor = Promise;

  defineProp(window, MARKER, {
    value: true,
    enumerable: false,
    configurable: false,
    writable: false,
  });

  // Private per-WebView secret injected only into TopFrame at document start.
  // Never exposed on window or DOM, preventing cross-origin iframe spoofing.
  const BRIDGE_TOKEN = "{{BRIDGE_TOKEN}}";

  const webkitHandlers = window.webkit && window.webkit.messageHandlers;
  const rawHandler = webkitHandlers && webkitHandlers.cavatinaWebAuthn;
  const rawPostMessage =
    rawHandler && typeof rawHandler.postMessage === "function"
      ? rawHandler.postMessage.bind(rawHandler)
      : null;

  if (webkitHandlers) {
    try {
      delete webkitHandlers.cavatinaWebAuthn;
    } catch (_) {
      // Non-configurable in some WebKit builds; BRIDGE_TOKEN still protects the bridge.
    }
  }

  function toBase64Url(buf) {
    if (typeof buf === "string") {
      return buf;
    }

    let bytes;
    if (buf instanceof ArrayBufferCtor) {
      bytes = new Uint8ArrayCtor(buf);
    } else if (isView(buf)) {
      bytes = new Uint8ArrayCtor(buf.buffer, buf.byteOffset, buf.byteLength);
    } else {
      throw new TypeErrorCtor("Expected ArrayBuffer or ArrayBufferView");
    }

    let binary = "";
    for (let i = 0; i < bytes.length; i += 1) {
      binary += String.fromCharCode(bytes[i]);
    }
    return btoaFn(binary)
      .replace(/\+/g, "-")
      .replace(/\//g, "_")
      .replace(/=+$/g, "");
  }

  function fromBase64Url(str) {
    if (typeof str !== "string") {
      throw new TypeErrorCtor("Expected base64url string");
    }
    let b64 = str.replace(/-/g, "+").replace(/_/g, "/");
    while (b64.length % 4 !== 0) {
      b64 += "=";
    }
    const binary = atobFn(b64);
    const bytes = new Uint8ArrayCtor(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    return bytes.buffer;
  }

  function clonePlain(value) {
    if (value === null || typeof value !== "object") {
      return value;
    }
    if (isArray(value)) {
      return value.map(clonePlain);
    }
    if (value instanceof ArrayBufferCtor || isView(value)) {
      return toBase64Url(value);
    }
    const out = {};
    const keys = objKeys(value);
    for (let i = 0; i < keys.length; i += 1) {
      const key = keys[i];
      const prop = value[key];
      if (prop !== undefined) {
        out[key] = clonePlain(prop);
      }
    }
    return out;
  }

  function serializeCreateOptions(pk) {
    if (!pk || typeof pk !== "object") {
      throw new TypeErrorCtor("Missing publicKey creation options");
    }
    const cloned = clonePlain(pk);
    if (pk.challenge !== undefined) {
      cloned.challenge = toBase64Url(pk.challenge);
    }
    if (pk.user && typeof pk.user === "object") {
      cloned.user = clonePlain(pk.user);
      if (pk.user.id !== undefined) {
        cloned.user.id = toBase64Url(pk.user.id);
      }
    }
    if (isArray(pk.excludeCredentials)) {
      cloned.excludeCredentials = pk.excludeCredentials.map((cred) => {
        const item = clonePlain(cred);
        if (cred && cred.id !== undefined) {
          item.id = toBase64Url(cred.id);
        }
        return item;
      });
    }
    return cloned;
  }

  function serializeGetOptions(pk) {
    if (!pk || typeof pk !== "object") {
      throw new TypeErrorCtor("Missing publicKey request options");
    }
    const cloned = clonePlain(pk);
    if (pk.challenge !== undefined) {
      cloned.challenge = toBase64Url(pk.challenge);
    }
    if (isArray(pk.allowCredentials)) {
      cloned.allowCredentials = pk.allowCredentials.map((cred) => {
        const item = clonePlain(cred);
        if (cred && cred.id !== undefined) {
          item.id = toBase64Url(cred.id);
        }
        return item;
      });
    }
    return cloned;
  }

  function makeDomException(errMsg) {
    const text = String(errMsg || "WebAuthn operation failed");
    const match = text.match(/^(?:Error:\s*)?([A-Za-z]+Error):\s*(.*)$/);
    if (match) {
      const name = match[1];
      const message = match[2] || name;
      return new DomExceptionCtor(message, name);
    }
    return new DomExceptionCtor(text, "NotAllowedError");
  }

  function parsePayload(json) {
    if (typeof json === "string") {
      return jsonParse(json);
    }
    if (json && typeof json === "object") {
      return json;
    }
    throw new DomExceptionCtor("Invalid credential payload from bridge", "UnknownError");
  }

  function createCredentialShell(fields) {
    const proto =
      typeof window.PublicKeyCredential === "function" &&
      window.PublicKeyCredential.prototype
        ? window.PublicKeyCredential.prototype
        : Object.prototype;
    const cred = objCreate(proto);
    const descriptors = {};
    const keys = objKeys(fields);
    for (let i = 0; i < keys.length; i += 1) {
      const key = keys[i];
      descriptors[key] = {
        value: fields[key],
        enumerable: true,
        configurable: true,
      };
    }
    defineProps(cred, descriptors);
    return cred;
  }

  function buildRegistrationCredential(json) {
    const data = parsePayload(json);
    const resp = data.response || {};
    const credType = data.type || "public-key";
    const transports = isArray(resp.transports)
      ? resp.transports.slice()
      : ["hybrid", "internal"];
    const extensions = data.extensions || {};

    const responseObj = {
      clientDataJSON: fromBase64Url(resp.clientDataJSON),
      attestationObject: fromBase64Url(resp.attestationObject),
      getTransports() {
        return transports.slice();
      },
    };

    return createCredentialShell({
      id: data.id,
      rawId: fromBase64Url(data.rawId),
      type: credType,
      authenticatorAttachment: "cross-platform",
      response: responseObj,
      getClientExtensionResults() {
        return extensions;
      },
      toJSON() {
        return {
          id: data.id,
          rawId: data.rawId,
          type: credType,
          authenticatorAttachment: "cross-platform",
          response: data.response,
          clientExtensionResults: extensions,
        };
      },
    });
  }

  function buildAssertionCredential(json) {
    const data = parsePayload(json);
    const resp = data.response || {};
    const credType = data.type || "public-key";
    const extensions = data.extensions || {};
    const userHandle =
      typeof resp.userHandle === "string" ? fromBase64Url(resp.userHandle) : null;

    const responseObj = {
      authenticatorData: fromBase64Url(resp.authenticatorData),
      clientDataJSON: fromBase64Url(resp.clientDataJSON),
      signature: fromBase64Url(resp.signature),
      userHandle,
    };

    return createCredentialShell({
      id: data.id,
      rawId: fromBase64Url(data.rawId),
      type: credType,
      authenticatorAttachment: "cross-platform",
      response: responseObj,
      getClientExtensionResults() {
        return extensions;
      },
      toJSON() {
        return {
          id: data.id,
          rawId: data.rawId,
          type: credType,
          authenticatorAttachment: "cross-platform",
          response: data.response,
          clientExtensionResults: extensions,
        };
      },
    });
  }

  function installPublicKeyCredentialHelpers() {
    if (typeof window.PublicKeyCredential !== "function") {
      function PublicKeyCredential() {}
      defineProp(window, "PublicKeyCredential", {
        value: PublicKeyCredential,
        configurable: true,
        writable: true,
      });
    }

    const pkc = window.PublicKeyCredential;

    defineProp(pkc, "isUserVerifyingPlatformAuthenticatorAvailable", {
      value: () => PromiseCtor.resolve(false),
      configurable: true,
      writable: true,
    });

    defineProp(pkc, "isConditionalMediationAvailable", {
      value: () => PromiseCtor.resolve(false),
      configurable: true,
      writable: true,
    });

    if (typeof pkc.parseCreationOptionsFromJSON !== "function") {
      defineProp(pkc, "parseCreationOptionsFromJSON", {
        value(options) {
          if (!options || typeof options !== "object") {
            throw new TypeErrorCtor("Invalid creation options JSON");
          }
          const parsed = clonePlain(options);
          parsed.challenge = fromBase64Url(options.challenge);
          if (options.user && typeof options.user === "object") {
            parsed.user = clonePlain(options.user);
            parsed.user.id = fromBase64Url(options.user.id);
          }
          if (isArray(options.excludeCredentials)) {
            parsed.excludeCredentials = options.excludeCredentials.map((cred) => {
              const item = clonePlain(cred);
              if (cred && typeof cred.id === "string") {
                item.id = fromBase64Url(cred.id);
              }
              return item;
            });
          }
          return parsed;
        },
        configurable: true,
        writable: true,
      });
    }

    if (typeof pkc.parseRequestOptionsFromJSON !== "function") {
      defineProp(pkc, "parseRequestOptionsFromJSON", {
        value(options) {
          if (!options || typeof options !== "object") {
            throw new TypeErrorCtor("Invalid request options JSON");
          }
          const parsed = clonePlain(options);
          parsed.challenge = fromBase64Url(options.challenge);
          if (isArray(options.allowCredentials)) {
            parsed.allowCredentials = options.allowCredentials.map((cred) => {
              const item = clonePlain(cred);
              if (cred && typeof cred.id === "string") {
                item.id = fromBase64Url(cred.id);
              }
              return item;
            });
          }
          return parsed;
        },
        configurable: true,
        writable: true,
      });
    }
  }

  async function postBridgeMessage(payload) {
    if (!rawPostMessage) {
      throw new DomExceptionCtor(
        "Cavatina passkey bridge is unavailable",
        "NotSupportedError"
      );
    }
    try {
      const envelope = jsonStringify({
        token: BRIDGE_TOKEN,
        op: payload.op,
        publicKey: payload.publicKey,
      });
      return await rawPostMessage(envelope);
    } catch (err) {
      const msg = err && err.message ? err.message : String(err);
      throw makeDomException(msg);
    }
  }

  function installCredentialsContainer() {
    if (!navigator.credentials) {
      defineProp(navigator, "credentials", {
        value: {},
        configurable: true,
        enumerable: true,
      });
    }

    const container = navigator.credentials;
    const origCreate =
      typeof container.create === "function"
        ? container.create.bind(container)
        : null;
    const origGet =
      typeof container.get === "function"
        ? container.get.bind(container)
        : null;

    defineProp(container, "create", {
      value: async function create(options) {
        if (options && options.publicKey) {
          if (options.signal && options.signal.aborted) {
            throw (
              options.signal.reason ||
              new DomExceptionCtor("The operation was aborted.", "AbortError")
            );
          }
          const reply = await postBridgeMessage({
            op: "create",
            publicKey: serializeCreateOptions(options.publicKey),
          });
          return buildRegistrationCredential(reply);
        }
        if (origCreate) {
          return origCreate(options);
        }
        throw new DomExceptionCtor("Unsupported credential type", "NotSupportedError");
      },
      configurable: true,
      writable: true,
    });

    defineProp(container, "get", {
      value: async function get(options) {
        if (options && options.publicKey) {
          if (options.signal && options.signal.aborted) {
            throw (
              options.signal.reason ||
              new DomExceptionCtor("The operation was aborted.", "AbortError")
            );
          }
          const reply = await postBridgeMessage({
            op: "get",
            publicKey: serializeGetOptions(options.publicKey),
          });
          return buildAssertionCredential(reply);
        }
        if (origGet) {
          return origGet(options);
        }
        throw new DomExceptionCtor("Unsupported credential type", "NotSupportedError");
      },
      configurable: true,
      writable: true,
    });
  }

  installPublicKeyCredentialHelpers();
  installCredentialsContainer();
})();
