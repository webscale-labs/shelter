{
  inputs.core.url = "git+file:///tmp/lk/core";
  inputs.core.inputs.lib.follows = "lib";
  inputs.lib.url = "git+file:///tmp/lk/lib";
  inputs.new.url = "git+file:///tmp/lk/utils";
  inputs.data = { url = "git+file:///tmp/lk/data"; flake = false; };
  inputs.part.url = "path:./part";
  inputs.part.inputs.lib.follows = "lib";
  outputs = { self, core, lib, new, data, part }: { api = 2; };
}
