# Node.js

Adds the commands `node`, `npm` and `npx`. It runs nothing in the background.

```sh
jve plugin install ge.javal.env.node
jve install node 22
node -v
```

- **Version per project:** `javal-env.toml` (`[tools]` `node = "22"`), `.nvmrc`,
  `.node-version` or `.tool-versions` in the project's folder. Without one, the newest
  installed version runs. `jve which npm` says which one and why.
- **Global packages** (`npm install -g`) go into the folder of the Node.js version that runs,
  and are removed with it. Their commands are not on your `PATH`, so `npx <package>` is
  easier. To keep one folder for all versions, run
  `npm config set prefix "%APPDATA%\npm"` and add that folder to your `PATH`.
- For a Node.js app with its own `.test` address, add an app site:
  `jve site add shop --proxy 3000`.
