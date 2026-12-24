import commonjs from "@rollup/plugin-commonjs";
import nodeResolve from "@rollup/plugin-node-resolve";

// One self-contained file in the plugin folder: the Stream Deck app does not install packages.
export default {
  input: "src/plugin.js",
  output: { file: "com.streamgg.deck.sdPlugin/bin/plugin.js", format: "es" },
  plugins: [nodeResolve({ exportConditions: ["node"], preferBuiltins: true }), commonjs()],
};
